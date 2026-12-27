//! Test runners for `justless test`: which runner a project or command uses,
//! where it starts, the facts Cargo reports about packages and targets, the
//! argument lists that select tests, and what the runner's output says ran.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use justless_core::workspace::Workspace;
use justless_graph::index::Index;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Cargo,
    Nextest,
    Pytest,
    Jest,
    Vitest,
    Bun,
    #[serde(rename = "node-test")]
    NodeTest,
    Playwright,
    Mocha,
    #[serde(rename = "deno-test")]
    DenoTest,
    #[serde(rename = "dart-test")]
    DartTest,
    Rspec,
    Minitest,
    Go,
    Dotnet,
    Maven,
    Gradle,
    Sbt,
    Phpunit,
    Mix,
    Swift,
    #[serde(rename = "zig-test")]
    ZigTest,
    #[serde(rename = "bazel-test")]
    BazelTest,
    Ctest,
    Command,
}

impl Kind {
    const META: [(Self, &'static str, &'static str); 25] = [
        (Self::Cargo, "cargo", "cargo test"),
        (Self::Nextest, "cargo nextest", "cargo nextest"),
        (Self::Pytest, "pytest", "pytest"),
        (Self::Jest, "jest", "jest"),
        (Self::Vitest, "vitest", "vitest"),
        (Self::Bun, "bun test", "bun test"),
        (Self::NodeTest, "node --test", "node --test"),
        (Self::Playwright, "playwright", "playwright test"),
        (Self::Mocha, "mocha", "mocha"),
        (Self::DenoTest, "deno test", "deno test"),
        (Self::DartTest, "dart test", "dart test"),
        (Self::Rspec, "rspec", "rspec"),
        (Self::Minitest, "minitest", "minitest"),
        (Self::Go, "go", "go test"),
        (Self::Dotnet, "dotnet test", "dotnet test"),
        (Self::Maven, "maven", "mvn test"),
        (Self::Gradle, "gradle", "gradle test"),
        (Self::Sbt, "sbt", "sbt test"),
        (Self::Phpunit, "phpunit", "phpunit"),
        (Self::Mix, "mix test", "mix test"),
        (Self::Swift, "swift test", "swift test"),
        (Self::ZigTest, "zig test", "zig test"),
        (Self::BazelTest, "bazel test", "bazel test"),
        (Self::Ctest, "ctest", "ctest"),
        (Self::Command, "command", ""),
    ];

    pub fn all() -> [Self; 25] {
        Self::META.map(|(kind, _, _)| kind)
    }

    pub fn label(self) -> &'static str {
        Self::META.iter().find(|(k, _, _)| *k == self).unwrap().1
    }

    /// The run family and command label recorded for this runner's steps.
    pub fn family(self) -> &'static str {
        Self::META.iter().find(|(k, _, _)| *k == self).unwrap().2
    }

    /// What one selected unit is for this runner.
    pub fn unit(self) -> &'static str {
        if self.is_js()
            || matches!(
                self,
                Self::DartTest | Self::Minitest | Self::Phpunit | Self::Mix
            )
        {
            "test file"
        } else if self == Self::Rspec {
            "spec file"
        } else if self.selects_classes() {
            "test class"
        } else if self == Self::BazelTest {
            "test target"
        } else {
            "test"
        }
    }

    pub fn is_cargo(self) -> bool {
        matches!(self, Self::Cargo | Self::Nextest)
    }

    /// The runners for C#, Java, Kotlin, Scala, PHP, Elixir and Swift, whose
    /// subsets are checked against the counts the runner prints.
    pub fn is_polyglot(self) -> bool {
        matches!(
            self,
            Self::Dotnet
                | Self::Maven
                | Self::Gradle
                | Self::Sbt
                | Self::Phpunit
                | Self::Mix
                | Self::Swift
        )
    }

    /// Runners that select whole test classes by name rather than files.
    pub fn selects_classes(self) -> bool {
        matches!(
            self,
            Self::Dotnet | Self::Maven | Self::Gradle | Self::Sbt | Self::Swift
        )
    }

    pub fn is_js(self) -> bool {
        matches!(
            self,
            Self::Jest
                | Self::Vitest
                | Self::Bun
                | Self::NodeTest
                | Self::Playwright
                | Self::Mocha
                | Self::DenoTest
        )
    }
}

/// Mocha discovery and setup facts read from CLI flags, `.mocharc.*`, or
/// `package.json`'s `"mocha"` section.
#[derive(Debug, Default)]
pub struct MochaConfig {
    /// Explicit spec patterns from `.mocharc.*` / `package.json["mocha"]`.
    /// Empty means Mocha's default directory (`test`).
    pub specs: Vec<String>,
    /// Allowed file extensions (without leading dot) for directory specs.
    /// Empty means Mocha's defaults (`js`, `cjs`, `mjs`).
    pub extensions: Vec<String>,
    /// Whether `--recursive` or `.mocharc` `recursive: true` is active.
    pub recursive: bool,
    /// Setup/loader modules from `--require`/`-r` or `.mocharc` `require`/`file`.
    pub requires: Vec<String>,
    /// Whether CLI passed `--no-config`.
    pub no_config: bool,
    /// Whether CLI passed `--no-package`.
    pub no_package: bool,
    /// Whether CLI passed `--extension` (overrides config `extension`).
    pub cli_extensions: bool,
}

/// Target facts for `zig test <file.zig>` and `zig build test`.
#[derive(Debug, Default)]
pub struct ZigConfig {
    /// Workspace-relative `.zig` file passed to `zig test <file.zig>`.
    pub target_file: Option<String>,
    /// True for `zig build test`, which has no universal test-filter flag.
    pub is_build: bool,
}

/// Wildcard target scope from a `bazel test` / `bazelisk test` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BazelScope {
    /// Recursive scope: `//...` (`""`) or `//pkg/...` (`"pkg"`).
    Recursive(String),
    /// Single-package wildcard: `//:all`/`//:*` (`""`) or `//pkg:all`/`//pkg:*` (`"pkg"`).
    PackageAll(String),
}

impl BazelScope {
    pub fn contains_pkg(&self, pkg: &str) -> bool {
        match self {
            Self::Recursive(root) => under(pkg, root),
            Self::PackageAll(target) => pkg == target,
        }
    }
}

/// Target-scope and command-prefix facts for `bazel test` / `bazelisk test`.
#[derive(Clone, Debug, Default)]
pub struct BazelConfig {
    /// Base command with target patterns removed, ready to append concrete
    /// `//pkg:target` labels.
    pub prefix: Vec<String>,
    /// Wildcard target scopes from the base command.
    pub scopes: Vec<BazelScope>,
    /// True when `--noworkspace_rc` or `--ignore_all_rc_files` was passed.
    pub ignore_workspace_rc: bool,
}

/// Command-prefix and build-directory facts for CMake's `ctest`.
#[derive(Clone, Debug, Default)]
pub struct CtestConfig {
    /// Base command ready to append `-R ^(name1|name2)$`.
    pub prefix: Vec<String>,
    /// Build directory passed to `--test-dir`, if any.
    pub test_dir: Option<String>,
}

/// One runner and the directory it starts in.
pub struct Runner {
    pub kind: Kind,
    /// Workspace-relative directory, empty for the workspace root.
    pub root: String,
    /// The command that runs this runner's full suite.
    pub base: Vec<String>,
    /// Why the command cannot be narrowed: it already selects tests.
    pub selects: Option<String>,
    /// A configuration file the base command reads that Justless could not, so
    /// which tests it runs is unknown and the whole suite runs.
    pub unreadable: Option<String>,
    /// A command Justless does not know how to narrow.
    pub unknown: Option<String>,
    /// Why the runner's facts could not be read; the full suite runs instead.
    pub error: Option<String>,
    pub cargo: Option<Cargo>,
    /// Where a command the user gave runs: their own directory.
    pub cwd: Option<String>,
    /// pytest's `python_files` patterns, empty for its defaults.
    pub python_files: Vec<String>,
    /// pytest's `testpaths`, as workspace-relative directories.
    pub testpaths: Vec<String>,
    /// Where the C#, Java, Kotlin, Scala, PHP, Elixir and Swift runners find tests.
    pub discovery: Discovery,
    /// Mocha configuration and `--require` facts.
    pub mocha: MochaConfig,
    /// True when Minitest runs via `rake test` (subset only via `TEST=<single_file>`).
    pub minitest_rake: bool,
    /// Zig test target / build-step facts.
    pub zig: Option<ZigConfig>,
    /// Bazel target scope and command-prefix facts.
    pub bazel: Option<BazelConfig>,
    /// CTest command-prefix and build-directory facts.
    pub ctest: Option<CtestConfig>,
}

/// What a runner's project files say about where its full suite finds tests,
/// and what Justless does not follow there.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Directories that hold the suite: .NET test projects, PHPUnit test
    /// suite directories. Empty for the runner's own conventions.
    pub dirs: Vec<String>,
    /// File name endings collected in `dirs`, such as PHPUnit's `Test.php`.
    pub suffixes: Vec<String>,
    /// Single test files a configuration lists.
    pub files: Vec<String>,
    /// Configuration that changes which tests the base command discovers in a
    /// way a subset cannot follow, such as Surefire includes or Mix `test_paths`.
    pub custom: Option<String>,
    /// Why one filter cannot address the base command's modules, such as a
    /// Maven reactor where `-Dtest` fails in modules without the classes.
    pub modules: Option<String>,
    /// Why a filter that names a class may leave out the test classes nested
    /// in it, such as Surefire before 3.0.0-M6 with JUnit 5 `@Nested`.
    pub nested: Option<String>,
}

impl Runner {
    fn new(kind: Kind, root: String, base: Vec<String>) -> Self {
        Self {
            kind,
            root,
            base,
            selects: None,
            unreadable: None,
            unknown: None,
            error: None,
            cargo: None,
            cwd: None,
            python_files: Vec::new(),
            testpaths: Vec::new(),
            discovery: Discovery::default(),
            mocha: MochaConfig::default(),
            minitest_rake: false,
            zig: None,
            bazel: None,
            ctest: None,
        }
    }

    fn with_selects(kind: Kind, root: &str, base: Vec<String>, selects: Option<String>) -> Self {
        let mut runner = Self::new(kind, root.to_owned(), base);
        runner.selects = selects;
        runner
    }

    fn unknown(root: &str, base: Vec<String>, reason: impl Into<String>) -> Self {
        let mut runner = Self::new(Kind::Command, root.to_owned(), base);
        runner.unknown = Some(reason.into());
        runner
    }

    fn check_local_bin(&mut self, workspace_root: &Path) {
        if let Some(bin) = self.base.first()
            && !workspace_root.join(&self.root).join(bin).is_file()
        {
            let dir = if self.root.is_empty() {
                "."
            } else {
                &self.root
            };
            self.error = Some(format!("{bin} is not installed in {dir}"));
        }
    }

    /// Whether pytest's full suite collects a workspace-relative file: its
    /// name matches `python_files` and it lies under `testpaths`, if set.
    pub fn pytest_collects(&self, file: &str) -> bool {
        let name = basename(file);
        let defaults = ["test_*.py".to_owned(), "*_test.py".to_owned()];
        let patterns = if self.python_files.is_empty() {
            &defaults[..]
        } else {
            &self.python_files[..]
        };
        name.ends_with(".py")
            && patterns.iter().any(|pattern| wildcard(pattern, name))
            && (self.testpaths.is_empty()
                || self.testpaths.iter().any(|directory| {
                    under(file, directory)
                        || (directory.contains(['*', '?']) && wildcard(directory, file))
                }))
    }

    /// Whether a workspace-relative file lies under this runner's root.
    pub fn contains(&self, file: &str) -> bool {
        under(file, &self.root)
    }

    /// `file` relative to the runner root.
    pub fn relative<'a>(&self, file: &'a str) -> &'a str {
        rel_to(file, &self.root)
    }
}

fn basename(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn rel_to<'a>(file: &'a str, dir: &str) -> &'a str {
    if dir.is_empty() {
        file
    } else {
        file.strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(file)
    }
}

pub use justless_graph::impact::{
    is_dart_test_path, is_deno_test_file, is_flutter_pubspec, js_test_stem, under,
};

/// A shell-style pattern with `*` and `?`, as pytest's `python_files` uses.
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((at, matched)) = star {
            p = at + 1;
            t = matched + 1;
            star = Some((at, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// What one pytest configuration file sets.
struct PytestConfig {
    files: Vec<String>,
    paths: Vec<String>,
    /// `addopts` as words, or `None` when its text does not split into words.
    addopts: Option<Vec<String>>,
    /// The configuration file, workspace-relative.
    source: String,
}

/// pytest's `python_files`, `testpaths` and `addopts` from the configuration in
/// `directory`, checked in pytest's order, with testpaths made workspace-relative.
/// A configuration file that exists but cannot be read is an error naming it,
/// since the options it may hold are unknown.
fn pytest_options(workspace: &Workspace, directory: &str) -> Result<Option<PytestConfig>, String> {
    let read = |name: &str| read_config(workspace, &join_rel(directory, name));
    let ini = |name: &'static str, text: &str, section: &str| {
        let (files, paths) = ini_options(text, section)?;
        let addopts = match ini_value(text, section, "addopts") {
            Some(raw) => shlex::split(&raw),
            None => Some(Vec::new()),
        };
        Some((name, files, paths, addopts))
    };
    let pyproject = |text: String| {
        let document = text.parse::<toml_edit::DocumentMut>().ok()?;
        let section = document.get("tool")?.get("pytest")?.get("ini_options")?;
        let list = |key: &str| -> Vec<String> {
            match section.get(key) {
                Some(item) if item.as_array().is_some() => item
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str())
                    .map(str::to_owned)
                    .collect(),
                Some(item) => item
                    .as_str()
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
                None => Vec::new(),
            }
        };
        let addopts = match section.get("addopts") {
            None => Some(Vec::new()),
            Some(item) => match item.as_array() {
                Some(array) => array
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned))
                    .collect(),
                None => item.as_str().and_then(shlex::split),
            },
        };
        Some((
            "pyproject.toml",
            list("python_files"),
            list("testpaths"),
            addopts,
        ))
    };
    let found = if let Some(text) = read("pytest.ini")? {
        ini("pytest.ini", &text, "pytest")
    } else if let Some(options) = read("pyproject.toml")?.and_then(pyproject) {
        Some(options)
    } else if let Some(options) = read("tox.ini")?.and_then(|text| ini("tox.ini", &text, "pytest"))
    {
        Some(options)
    } else {
        read("setup.cfg")?.and_then(|text| ini("setup.cfg", &text, "tool:pytest"))
    };
    let Some((name, files, paths, addopts)) = found else {
        return Ok(None);
    };
    let paths = paths
        .iter()
        .map(|path| {
            join_rel(
                directory,
                path.trim_start_matches("./").trim_end_matches('/'),
            )
        })
        .collect();
    Ok(Some(PytestConfig {
        files,
        paths,
        addopts,
        source: join_rel(directory, name),
    }))
}

/// Each key's text in an ini file's section, continuation lines joined with
/// spaces, or `None` without the section.
fn ini_section(text: &str, section: &str) -> Option<BTreeMap<String, String>> {
    let header = format!("[{section}]");
    let mut inside = false;
    let mut found = false;
    let mut key = String::new();
    let mut values = BTreeMap::<String, String>::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            inside = trimmed == header;
            found |= inside;
            key.clear();
            continue;
        }
        if !inside || trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        let value = if line.starts_with(char::is_whitespace) && !key.is_empty() {
            trimmed
        } else if let Some((name, value)) = trimmed.split_once(['=', ':']) {
            key = name.trim().to_owned();
            value.trim()
        } else {
            continue;
        };
        let entry = values.entry(key.clone()).or_default();
        if !entry.is_empty() && !value.is_empty() {
            entry.push(' ');
        }
        entry.push_str(value);
    }
    found.then_some(values)
}

/// `python_files` and `testpaths` in an ini file's section, or `None` without the section.
fn ini_options(text: &str, section: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut values = ini_section(text, section)?;
    let mut words = |key: &str| -> Vec<String> {
        values
            .remove(key)
            .map(|value| value.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let files = words("python_files");
    Some((files, words("testpaths")))
}

/// One key's text in an ini file's section.
fn ini_value(text: &str, section: &str, key: &str) -> Option<String> {
    ini_section(text, section)?.remove(key)
}

fn parent(file: &str) -> &str {
    match file.rsplit_once('/') {
        Some((directory, _)) => directory,
        None => "",
    }
}

/// The facts `cargo metadata --no-deps` reports, plus what only the manifests say.
pub struct Cargo {
    pub packages: Vec<Package>,
    /// Packages the base command tests, by name.
    pub scope: BTreeSet<String>,
    /// Manifests of Cargo packages that are not members, such as fixtures.
    pub outside: Vec<String>,
    /// Workspace-relative manifest of the Cargo workspace root.
    pub root_manifest: String,
}

pub struct Package {
    /// The name as written in the manifest, which `-p` expects.
    pub name: String,
    pub dir: String,
    pub manifest: String,
    pub targets: Vec<Target>,
    /// Member packages this package depends on, of any dependency kind.
    pub depends: BTreeSet<String>,
    pub features: BTreeMap<String, Vec<String>>,
}

pub struct Target {
    pub kind: String,
    pub name: String,
    pub src: String,
    pub required: Vec<String>,
    pub test: bool,
    pub doctest: bool,
    pub harness: bool,
    /// The first segment of the index's qualified names for this target.
    pub index_name: String,
}

fn is_lib_kind(kind: &str) -> bool {
    matches!(
        kind,
        "lib" | "proc-macro" | "rlib" | "dylib" | "cdylib" | "staticlib"
    )
}

impl Target {
    /// The flag that selects this target in `cargo test`, if one does.
    pub fn flag(&self) -> Option<Vec<String>> {
        if self.is_lib() {
            return Some(vec!["--lib".into()]);
        }
        Some(match self.kind.as_str() {
            "bin" => vec!["--bin".into(), self.name.clone()],
            "test" => vec!["--test".into(), self.name.clone()],
            "example" if self.test => vec!["--example".into(), self.name.clone()],
            _ => return None,
        })
    }

    /// The flag that builds this target. Plain `cargo test` compiles every
    /// example, even one whose tests are off, so an example always has one.
    pub fn build_flag(&self) -> Option<Vec<String>> {
        match self.kind.as_str() {
            "example" => Some(vec!["--example".into(), self.name.clone()]),
            _ => self.flag(),
        }
    }

    /// The target's identity within its package. A name alone is ambiguous:
    /// `api` can be both a library and a binary, and `summary` both an
    /// integration test and an example.
    pub fn id(&self) -> String {
        format!("{}:{}", self.kind, self.name)
    }

    pub fn is_lib(&self) -> bool {
        is_lib_kind(&self.kind)
    }

    /// How the plan names the target: `ledger-core --lib`, `api --test cli`.
    pub fn describe(&self, package: &str) -> String {
        match self.build_flag() {
            Some(flag) => format!("{package} {}", flag.join(" ")),
            None => format!("{package} {} {}", self.kind, self.name),
        }
    }
    /// The binary ID `cargo nextest` prints for this target within `package`.
    pub fn nextest_id(&self, package: &str) -> String {
        if self.is_lib() {
            return package.to_owned();
        }
        match self.kind.as_str() {
            "bin" => format!("{package}::bin/{}", self.name),
            "example" => format!("{package}::example/{}", self.name),
            "bench" => format!("{package}::bench/{}", self.name),
            _ => format!("{package}::{}", self.name),
        }
    }
}

/// The Cargo option slice from a `cargo test` or `cargo nextest run` command,
/// before any `--`.
pub fn cargo_user_args(base: &[String]) -> Vec<String> {
    let words: Vec<&str> = base.iter().map(String::as_str).collect();
    let unwrapped = justless_shell::filters::unwrap_tool(&words);
    let tail = match unwrapped {
        [prog, "nextest", "run" | "r", rest @ ..]
            if Path::new(prog).file_name().and_then(|n| n.to_str()) == Some("cargo") =>
        {
            rest
        }
        [prog, "test", rest @ ..]
            if Path::new(prog).file_name().and_then(|n| n.to_str()) == Some("cargo") =>
        {
            rest
        }
        _ => &words[2.min(words.len())..],
    };
    tail.iter()
        .take_while(|word| **word != "--")
        .map(|word| (*word).to_owned())
        .collect()
}

impl Package {
    /// The target with an identity from [`Target::id`].
    pub fn target_by_id(&self, id: &str) -> Option<&Target> {
        self.targets.iter().find(|target| target.id() == id)
    }
}

impl Cargo {
    pub fn package(&self, name: &str) -> Option<&Package> {
        self.packages.iter().find(|package| package.name == name)
    }

    /// The member package that owns a workspace-relative file, unless a nested
    /// non-member package owns it first.
    pub fn owner(&self, file: &str) -> Option<&Package> {
        let member = self
            .packages
            .iter()
            .filter(|package| under(file, &package.dir))
            .max_by_key(|package| package.dir.len())?;
        let nested = self.outside.iter().any(|manifest| {
            let directory = parent(manifest);
            directory.len() > member.dir.len() && under(file, directory)
        });
        (!nested).then_some(member)
    }

    /// The package and target for an index qualified-name prefix.
    pub fn target(&self, index_name: &str) -> Option<(&Package, &Target)> {
        self.packages.iter().find_map(|package| {
            package
                .targets
                .iter()
                .find(|target| target.index_name == index_name)
                .map(|target| (package, target))
        })
    }

    /// Packages in scope that depend on any of `names`, directly or not, plus `names`.
    pub fn dependents(&self, names: &BTreeSet<String>) -> BTreeSet<String> {
        let mut found = names.clone();
        loop {
            let before = found.len();
            for package in &self.packages {
                if package.depends.iter().any(|name| found.contains(name)) {
                    found.insert(package.name.clone());
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    /// Packages `name` depends on among members, transitively, plus itself.
    pub fn closure(&self, name: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::from([name.to_owned()]);
        let mut queue = vec![name.to_owned()];
        while let Some(next) = queue.pop() {
            if let Some(package) = self.package(&next) {
                for dependency in &package.depends {
                    if found.insert(dependency.clone()) {
                        queue.push(dependency.clone());
                    }
                }
            }
        }
        found
    }
}

/// Features the user's cargo arguments enable for `package`.
pub fn enabled_features(package: &Package, args: &[String]) -> Option<BTreeSet<String>> {
    let mut all = false;
    let mut defaults = true;
    let mut requested = BTreeSet::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--" => break,
            "--all-features" => all = true,
            "--no-default-features" => defaults = false,
            "--features" | "-F" => {
                if let Some(value) = words.next() {
                    requested.extend(split_features(value));
                }
            }
            other => {
                if let Some(value) = other
                    .strip_prefix("--features=")
                    .or_else(|| other.strip_prefix("-F"))
                {
                    requested.extend(split_features(value));
                }
            }
        }
    }
    if all {
        return None;
    }
    if defaults {
        requested.insert("default".into());
    }
    let mut enabled = BTreeSet::new();
    let mut queue: Vec<String> = requested
        .into_iter()
        .map(|feature| {
            // `package/feature` names a dependency's feature; keep the local part.
            feature
                .rsplit_once('/')
                .map_or(feature.clone(), |(_, local)| local.to_owned())
        })
        .collect();
    while let Some(feature) = queue.pop() {
        if !enabled.insert(feature.clone()) {
            continue;
        }
        for implied in package.features.get(&feature).into_iter().flatten() {
            if !implied.contains(':') && !implied.contains('/') {
                queue.push(implied.clone());
            }
        }
    }
    Some(enabled)
}

fn split_features(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split([',', ' '])
        .filter(|feature| !feature.is_empty())
        .map(str::to_owned)
}

/// Runs `cargo metadata --no-deps --offline` and reads harness and package
/// facts from the manifests it names.
fn cargo_facts(
    workspace: &Workspace,
    index: &Index,
    directory: &Path,
    manifest_path: Option<&str>,
) -> Result<Cargo> {
    let mut command = Command::new("cargo");
    command
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(directory);
    if let Some(path) = manifest_path {
        command.args(["--manifest-path", path]);
    }
    let output = command.output().context("run cargo metadata")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let line = message
            .lines()
            .find(|line| line.starts_with("error"))
            .or_else(|| message.lines().next())
            .unwrap_or("no output");
        bail!("cargo metadata failed: {}", line.trim());
    }
    let metadata: Value =
        serde_json::from_slice(&output.stdout).context("decode cargo metadata")?;
    let relative = |path: &str| -> Option<String> {
        let path = Path::new(path);
        let canonical = path.canonicalize().ok();
        let path = canonical.as_deref().unwrap_or(path);
        path.strip_prefix(&workspace.root)
            .ok()?
            .to_str()
            .map(str::to_owned)
    };
    let root_dir = metadata["workspace_root"].as_str().unwrap_or_default();
    let root_manifest = relative(&format!("{root_dir}/Cargo.toml"))
        .context("the Cargo workspace lies outside the Justless workspace")?;
    let members: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let defaults: Option<BTreeSet<&str>> = metadata["workspace_default_members"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect());
    let mut packages = Vec::new();
    let mut default_names = BTreeSet::new();
    let mut names = BTreeSet::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let id = package["id"].as_str().unwrap_or_default();
        if !members.contains(id) {
            continue;
        }
        let name = package["name"].as_str().unwrap_or_default().to_owned();
        names.insert(name.clone());
        if defaults.as_ref().is_none_or(|list| list.contains(id)) {
            default_names.insert(name.clone());
        }
        let manifest = relative(package["manifest_path"].as_str().unwrap_or_default())
            .context("a Cargo package lies outside the Justless workspace")?;
        let dir = parent(&manifest).to_owned();
        let document = justless_core::text::read_regular_to_string(&workspace.root.join(&manifest))
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok());
        let rust_package = package_index_name(&name);
        let mut targets = Vec::new();
        for target in package["targets"].as_array().into_iter().flatten() {
            let kind = target["kind"]
                .as_array()
                .and_then(|kinds| kinds.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let target_name = target["name"].as_str().unwrap_or_default().to_owned();
            let Some(src) = relative(target["src_path"].as_str().unwrap_or_default()) else {
                continue;
            };
            let section = match kind.as_str() {
                "bin" => Some("bin"),
                "test" => Some("test"),
                "example" => Some("example"),
                "bench" => Some("bench"),
                _ => None,
            };
            let declared = section.and_then(|section| {
                document
                    .as_ref()?
                    .get(section)?
                    .as_array_of_tables()?
                    .iter()
                    .find(|item| {
                        item.get("name").and_then(|v| v.as_str()) == Some(target_name.as_str())
                    })
                    .cloned()
            });
            let harness = if let Some(item) = &declared {
                item.get("harness")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
            } else if kind == "lib" || kind == "proc-macro" {
                document
                    .as_ref()
                    .and_then(|doc| doc.get("lib")?.get("harness")?.as_bool())
                    .unwrap_or(true)
            } else {
                true
            };
            let explicit = declared
                .as_ref()
                .is_some_and(|item| item.get("path").is_some());
            let within = src
                .strip_prefix(&dir)
                .map(|rest| rest.trim_start_matches('/'))
                .unwrap_or(&src)
                .to_owned();
            let index_name = if is_lib_kind(&kind) || explicit {
                target_name.replace('-', "_")
            } else if kind == "custom-build" {
                format!("{rust_package}_build")
            } else {
                auto_index_name(&rust_package, &within)
                    .unwrap_or_else(|| target_name.replace('-', "_"))
            };
            targets.push(Target {
                kind,
                name: target_name,
                src,
                required: target["required-features"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                test: target["test"].as_bool().unwrap_or(true),
                doctest: target["doctest"].as_bool().unwrap_or(false),
                harness,
                index_name,
            });
        }
        let depends = package["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|dependency| dependency["path"].is_string())
            .filter_map(|dependency| dependency["name"].as_str().map(str::to_owned))
            .collect();
        let features = package["features"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, implied)| {
                (
                    name.clone(),
                    implied
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                )
            })
            .collect();
        packages.push(Package {
            name,
            dir,
            manifest,
            targets,
            depends,
            features,
        });
    }
    for package in &mut packages {
        package.depends.retain(|name| names.contains(name));
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    // The base command tests the package in the directory it runs in, or the
    // default members.
    let cwd = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_path_buf())
        .strip_prefix(&workspace.root)
        .ok()
        .and_then(Path::to_str)
        .unwrap_or("")
        .to_owned();
    let root_dir_relative = parent(&root_manifest).to_owned();
    let scope = match packages
        .iter()
        .filter(|package| package.dir != root_dir_relative && under(&cwd, &package.dir))
        .max_by_key(|package| package.dir.len())
    {
        Some(package) if manifest_path.is_none() => BTreeSet::from([package.name.clone()]),
        _ => default_names,
    };
    let member_manifests: BTreeSet<&str> = packages
        .iter()
        .map(|package| package.manifest.as_str())
        .collect();
    let outside = index
        .files
        .keys()
        .filter(|file| basename(file) == "Cargo.toml")
        .filter(|file| !member_manifests.contains(file.as_str()) && **file != root_manifest)
        .cloned()
        .collect();
    Ok(Cargo {
        packages,
        scope,
        outside,
        root_manifest,
    })
}

fn package_index_name(name: &str) -> String {
    name.replace('-', "_")
}

/// The index names targets Cargo discovers by location as `{package}_{kind}_{name}`.
fn auto_index_name(package: &str, within: &str) -> Option<String> {
    if within == "src/main.rs" {
        return Some(format!("{package}_bin"));
    }
    if within == "build.rs" {
        return Some(format!("{package}_build"));
    }
    for (prefix, kind) in [
        ("src/bin/", "bin"),
        ("tests/", "test"),
        ("examples/", "example"),
        ("benches/", "bench"),
    ] {
        let Some(rest) = within.strip_prefix(prefix) else {
            continue;
        };
        let name = match rest.split_once('/') {
            Some((name, "main.rs")) => name,
            None => rest.strip_suffix(".rs")?,
            _ => return None,
        };
        return Some(format!("{package}_{kind}_{name}"));
    }
    None
}

fn attach_cargo_facts(
    workspace: &Workspace,
    index: &Index,
    directory: &Path,
    manifest_path: Option<&str>,
    runner: &mut Runner,
) {
    match cargo_facts(workspace, index, directory, manifest_path) {
        Ok(facts) => {
            runner.root = parent(&facts.root_manifest).to_owned();
            runner.cargo = Some(facts);
        }
        Err(error) => runner.error = Some(format!("{error:#}")),
    }
}

/// The runners for a base command, or for the project's markers without one.
pub fn detect(
    workspace: &Workspace,
    index: &Index,
    command: Option<&[String]>,
) -> Result<Vec<Runner>> {
    let cwd = workspace
        .cwd
        .strip_prefix(&workspace.root)
        .ok()
        .and_then(Path::to_str)
        .unwrap_or("")
        .to_owned();
    if let Some(command) = command {
        let mut runner = classify(workspace, index, &cwd, command);
        runner.cwd = Some(cwd);
        return Ok(vec![runner]);
    }
    let mut runners = Vec::new();
    // Cargo: the workspace root manifest, or each top-level package or workspace.
    let manifests: Vec<&String> = index
        .files
        .keys()
        .filter(|file| basename(file) == "Cargo.toml")
        .collect();
    let tops: Vec<&String> = manifests
        .iter()
        .copied()
        .filter(|manifest| {
            let directory = parent(manifest);
            !manifests.iter().any(|other| {
                let outer = parent(other);
                outer.len() < directory.len() && under(directory, outer)
            })
        })
        .collect();
    for manifest in tops {
        let directory = parent(manifest).to_owned();
        let mut runner = Runner::new(Kind::Cargo, directory.clone(), words(&["cargo", "test"]));
        attach_cargo_facts(
            workspace,
            index,
            &workspace.root.join(&directory),
            None,
            &mut runner,
        );
        runners.push(runner);
    }
    // pytest: configuration files, or test files at the root without one.
    let mut pytest_roots = BTreeSet::new();
    for file in index.files.keys() {
        let marker = match basename(file) {
            "pytest.ini" => true,
            "pyproject.toml" => contains(workspace, file, "[tool.pytest"),
            "setup.cfg" => contains(workspace, file, "[tool:pytest]"),
            "tox.ini" => contains(workspace, file, "[pytest]"),
            _ => false,
        };
        if marker {
            pytest_roots.insert(parent(file).to_owned());
        }
    }
    // Bazel workspaces (`MODULE.bazel`, `WORKSPACE.bazel`, `WORKSPACE`) that
    // hold at least one `BUILD` / `BUILD.bazel` file.
    let bazel_roots: Vec<String> = top_dirs(index, |name| {
        matches!(name, "MODULE.bazel" | "WORKSPACE.bazel" | "WORKSPACE")
    })
    .into_iter()
    .filter(|root| {
        index
            .files
            .keys()
            .any(|file| under(file, root) && matches!(basename(file), "BUILD" | "BUILD.bazel"))
    })
    .collect();
    // Without configuration, only test files where pytest's own discovery from
    // the root would start count: at the root or in a top-level tests directory.
    // A stray script elsewhere, such as scripts/test_tool.py, is not a suite.
    // Skip the unconfigured pytest fallback when the root is a Bazel workspace.
    if pytest_roots.is_empty()
        && !bazel_roots.iter().any(|root| root.is_empty())
        && index.files.keys().any(|file| {
            let name = basename(file);
            let place =
                !file.contains('/') || file.starts_with("tests/") || file.starts_with("test/");
            place
                && file.ends_with(".py")
                && (name == "conftest.py"
                    || name.starts_with("test_")
                    || name.ends_with("_test.py"))
        })
    {
        pytest_roots.insert(String::new());
    }
    for root in pytest_roots {
        let venv = workspace.root.join(&root).join(".venv/bin/python");
        let base = if venv.is_file() {
            words(&[".venv/bin/python", "-m", "pytest"])
        } else {
            words(&["python3", "-m", "pytest"])
        };
        let mut runner = Runner::new(Kind::Pytest, root, base);
        pytest_configure(workspace, &mut runner);
        runners.push(runner);
    }
    // JavaScript/TypeScript runners: Jest, Vitest, Bun test, Node --test, Playwright.
    let mut js_roots = BTreeSet::new();
    for file in index.files.keys() {
        if basename(file) != "package.json" {
            continue;
        }
        let directory = parent(file).to_owned();
        let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(file))
        else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let listed = |tool: &str| {
            ["dependencies", "devDependencies"]
                .iter()
                .any(|key| json[key].get(tool).is_some())
        };
        let configured = |prefix: &str| {
            index
                .files
                .keys()
                .any(|other| parent(other) == directory && basename(other).starts_with(prefix))
        };
        let has_file = |name: &str| index.files.contains_key(&join_rel(&directory, name));
        let jest = listed("jest") || json.get("jest").is_some() || configured("jest.config.");
        let vitest = listed("vitest") || configured("vitest.config.");
        match (jest, vitest) {
            (true, true) => bail!(
                "{file} lists both jest and vitest; pass the runner after --, e.g. {} test --affected -- npx vitest run",
                workspace.justless()
            ),
            (true, false) | (false, true) => {
                let kind = if jest { Kind::Jest } else { Kind::Vitest };
                let base = match kind {
                    Kind::Jest => words(&["node_modules/.bin/jest"]),
                    _ => words(&["node_modules/.bin/vitest", "run"]),
                };
                let mut runner = Runner::new(kind, directory.clone(), base);
                runner.check_local_bin(&workspace.root);
                js_roots.insert(directory);
                runners.push(runner);
                continue;
            }
            (false, false) => {}
        }
        // Check scripts.test for explicit `bun test`, `node --test`, `playwright test`,
        // `deno test`, or `mocha`.
        let mut script_rejected = false;
        if let Some(script) = json["scripts"]["test"].as_str() {
            match resolve_script(&directory, script, false) {
                Ok(Some(mut runner)) => {
                    if matches!(runner.kind, Kind::Playwright | Kind::Mocha)
                        && runner
                            .base
                            .first()
                            .is_some_and(|b| b.starts_with("node_modules/"))
                    {
                        runner.check_local_bin(&workspace.root);
                    }
                    if runner.kind == Kind::Mocha && runner.selects.is_none() {
                        mocha_facts(workspace, &mut runner);
                    }
                    js_roots.insert(directory);
                    runners.push(runner);
                    continue;
                }
                Err(_) => script_rejected = true,
                Ok(None) => {}
            }
        }
        // Mocha via package.json dependency/config or `.mocharc.*` when scripts.test
        // does not already define a different custom command.
        if !script_rejected
            && json["scripts"]["test"].is_null()
            && (listed("mocha") || json.get("mocha").is_some() || configured(".mocharc."))
        {
            let mut runner = Runner::new(
                Kind::Mocha,
                directory.clone(),
                words(&["node_modules/.bin/mocha"]),
            );
            runner.check_local_bin(&workspace.root);
            mocha_facts(workspace, &mut runner);
            js_roots.insert(directory);
            runners.push(runner);
            continue;
        }
        // Bun test via bunfig.toml `[test]` or Bun lockfile + Bun types with test files.
        let bunfig_path = join_rel(&directory, "bunfig.toml");
        let bunfig_tests =
            index.files.contains_key(&bunfig_path) && contains(workspace, &bunfig_path, "[test]");
        let bun_project =
            (has_file("bun.lock") || has_file("bun.lockb") || has_file("bunfig.toml"))
                && (listed("@types/bun") || listed("bun-types"))
                && index
                    .files
                    .keys()
                    .any(|other| under(other, &directory) && is_bun_test_file(other));
        if bunfig_tests || bun_project {
            js_roots.insert(directory.clone());
            runners.push(Runner::new(Kind::Bun, directory, words(&["bun", "test"])));
        }
    }
    // Standalone bunfig.toml with [test] and no package.json in the same directory.
    for file in index.files.keys() {
        if basename(file) != "bunfig.toml" {
            continue;
        }
        let directory = parent(file).to_owned();
        if !js_roots.contains(&directory) && contains(workspace, file, "[test]") {
            js_roots.insert(directory.clone());
            runners.push(Runner::new(Kind::Bun, directory, words(&["bun", "test"])));
        }
    }
    // Deno: `deno.json` or `deno.jsonc` alongside at least one Deno test file.
    let mut deno_roots = BTreeSet::new();
    for file in index.files.keys() {
        if matches!(basename(file), "deno.json" | "deno.jsonc") {
            let directory = parent(file).to_owned();
            if !js_roots.contains(&directory)
                && index
                    .files
                    .keys()
                    .any(|other| under(other, &directory) && is_deno_test_file(other))
            {
                deno_roots.insert(directory);
            }
        }
    }
    for root in deno_roots {
        runners.push(Runner::new(Kind::DenoTest, root, words(&["deno", "test"])));
    }
    // Dart / Flutter: each `pubspec.yaml` package with at least one `test/*_test.dart`.
    let mut dart_roots = BTreeSet::new();
    for file in index.files.keys() {
        if basename(file) != "pubspec.yaml" {
            continue;
        }
        let directory = parent(file).to_owned();
        if index
            .files
            .keys()
            .any(|other| is_dart_test_file(&directory, other))
        {
            dart_roots.insert((directory, file.as_str()));
        }
    }
    for (root, pubspec) in dart_roots {
        let base = if is_flutter_pubspec(workspace, pubspec) {
            words(&["flutter", "test"])
        } else {
            words(&["dart", "test"])
        };
        runners.push(Runner::new(Kind::DartTest, root, base));
    }
    // Ruby RSpec: `.rspec` or a Gemfile listing `rspec`, alongside at least one `*_spec.rb`.
    let mut rspec_roots = BTreeSet::new();
    for file in index.files.keys() {
        let name = basename(file);
        let marker = name == ".rspec" || (name == "Gemfile" && contains(workspace, file, "rspec"));
        if marker {
            let directory = parent(file).to_owned();
            if index
                .files
                .keys()
                .any(|other| under(other, &directory) && other.ends_with("_spec.rb"))
            {
                rspec_roots.insert(directory);
            }
        }
    }
    for root in rspec_roots {
        let base = if index.files.contains_key(&join_rel(&root, "Gemfile")) {
            words(&["bundle", "exec", "rspec"])
        } else {
            words(&["rspec"])
        };
        runners.push(Runner::new(Kind::Rspec, root, base));
    }
    // Ruby Minitest / Rails test: `bin/rails` or a Gemfile listing `rails` or
    // `minitest`, alongside at least one `test/**/*_test.rb`.
    let mut minitest_roots = BTreeSet::new();
    for file in index.files.keys() {
        let directory = if file == "bin/rails" || file.ends_with("/bin/rails") {
            Some(parent(parent(file)).to_owned())
        } else if basename(file) == "Gemfile"
            && (contains(workspace, file, "rails") || contains(workspace, file, "minitest"))
        {
            Some(parent(file).to_owned())
        } else {
            None
        };
        if let Some(directory) = directory
            && index
                .files
                .keys()
                .any(|other| is_minitest_file(&directory, other))
        {
            minitest_roots.insert(directory);
        }
    }
    for root in minitest_roots {
        let has_bin_rails = index.files.contains_key(&join_rel(&root, "bin/rails"))
            || workspace.root.join(&root).join("bin/rails").is_file();
        let gemfile = join_rel(&root, "Gemfile");
        let has_gemfile = index.files.contains_key(&gemfile);
        if has_bin_rails {
            runners.push(Runner::new(
                Kind::Minitest,
                root,
                words(&["bin/rails", "test"]),
            ));
        } else if has_gemfile && contains(workspace, &gemfile, "rails") {
            runners.push(Runner::new(
                Kind::Minitest,
                root,
                words(&["bundle", "exec", "rails", "test"]),
            ));
        } else if index.files.contains_key(&join_rel(&root, "Rakefile")) {
            let base = if has_gemfile {
                words(&["bundle", "exec", "rake", "test"])
            } else {
                words(&["rake", "test"])
            };
            let mut runner = Runner::new(Kind::Minitest, root, base);
            runner.minitest_rake = true;
            runners.push(runner);
        }
    }
    // Zig: top-level `build.zig` projects (`zig build test` falls back honestly).
    for root in top_dirs(index, |name| name == "build.zig") {
        let mut runner = Runner::new(Kind::ZigTest, root, words(&["zig", "build", "test"]));
        runner.zig = Some(ZigConfig {
            target_file: None,
            is_build: true,
        });
        runners.push(runner);
    }
    // Go: each module.
    for file in index.files.keys() {
        if basename(file) == "go.mod" {
            runners.push(Runner::new(
                Kind::Go,
                parent(file).to_owned(),
                words(&["go", "test", "./..."]),
            ));
        }
    }
    // A Go module directory may hold no indexed go.mod if it is ignored; nothing to do.
    detect_polyglot(workspace, index, &mut runners)?;
    // CMake / CTest: each outermost `CMakeLists.txt` tree that enables or adds tests.
    for root in top_dirs(index, |name| name == "CMakeLists.txt") {
        if cmake_has_tests(workspace, index, &root) {
            let mut runner = Runner::new(Kind::Ctest, root, words(&["ctest"]));
            runner.ctest = Some(CtestConfig {
                prefix: words(&["ctest"]),
                test_dir: None,
            });
            runners.push(runner);
        }
    }
    // Bazel: auto-detect only at roots not already claimed by another runner.
    for root in bazel_roots {
        if runners.iter().any(|existing| existing.root == root) {
            continue;
        }
        let mut runner = Runner::new(Kind::BazelTest, root, words(&["bazel", "test", "//..."]));
        runner.bazel = Some(BazelConfig {
            prefix: words(&["bazel", "test"]),
            scopes: vec![BazelScope::Recursive(String::new())],
            ignore_workspace_rc: false,
        });
        bazel_facts(workspace, &mut runner);
        runners.push(runner);
    }
    if runners.is_empty() {
        bail!(
            "no test runner detected; pass one after --, e.g. {} test --affected -- cargo test",
            workspace.justless()
        );
    }
    runners.sort_by(|a, b| (a.kind, &a.root).cmp(&(b.kind, &b.root)));
    Ok(runners)
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| (*word).to_owned()).collect()
}

/// Reads a test runner's configuration as a regular file. A file that does not
/// exist is `Ok(None)`. Any other failure, such as a named pipe, a device or
/// text that is not UTF-8, is the reason to run the whole suite, since the
/// rules the file may hold are unknown.
pub(crate) fn read_config(workspace: &Workspace, rel: &str) -> Result<Option<String>, String> {
    match justless_core::text::read_regular_to_string(&workspace.root.join(rel)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "{rel} could not be read ({error}), so its test rules are unknown"
        )),
    }
}

fn contains(workspace: &Workspace, file: &str, needle: &str) -> bool {
    justless_core::text::read_regular_to_string(&workspace.root.join(file))
        .is_ok_and(|text| text.contains(needle))
}

/// Directories holding a file whose name `named` accepts, leaving out those
/// inside another such directory.
fn top_dirs(index: &Index, named: impl Fn(&str) -> bool) -> Vec<String> {
    let dirs: BTreeSet<String> = index
        .files
        .keys()
        .filter(|file| named(basename(file)))
        .map(|file| parent(file).to_owned())
        .collect();
    dirs.iter()
        .filter(|dir| {
            !dirs
                .iter()
                .any(|outer| outer.len() < dir.len() && under(dir, outer))
        })
        .cloned()
        .collect()
}

/// The definitions the index records in `file`, outermost first.
fn file_definitions(index: &Index, file: &str) -> Vec<usize> {
    let mut ids = index.at(&justless_core::workspace::Location {
        file: file.to_owned(),
        start: 0,
        end: usize::MAX,
    });
    ids.sort_by_key(|&id| index.definitions[id].location.start);
    ids
}

/// A repository-local wrapper such as `./mvnw`, when it is a regular file the
/// user can execute.
fn local_wrapper(workspace: &Workspace, root: &str, name: &str) -> Option<String> {
    let path = workspace.root.join(join_rel(root, name));
    let metadata = fs::metadata(&path).ok()?;
    (metadata.is_file() && executable(&metadata)).then(|| format!("./{name}"))
}

#[cfg(unix)]
fn executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    true
}

/// Whether `file` is Java or Kotlin under `src/test/java` or `src/test/kotlin`
/// of the project at `root`, where Maven and Gradle compile tests by default.
pub fn jvm_test_source(root: &str, file: &str) -> bool {
    (file.ends_with(".java") || file.ends_with(".kt")) && under(file, root) && {
        let relative = rel_to(file, root);
        relative.starts_with("src/test/java/") || relative.starts_with("src/test/kotlin/")
    }
}

/// Whether `file` is Scala or Java under `src/test/scala` or `src/test/java`
/// of the sbt project at `root`.
pub fn sbt_test_source(root: &str, file: &str) -> bool {
    (file.ends_with(".scala") || file.ends_with(".java")) && under(file, root) && {
        let relative = rel_to(file, root);
        relative.starts_with("src/test/scala/") || relative.starts_with("src/test/java/")
    }
}

/// Surefire's default includes: `Test*`, `*Test`, `*Tests` and `*TestCase`.
pub fn surefire_class(name: &str) -> bool {
    name.starts_with("Test")
        || name.ends_with("Test")
        || name.ends_with("Tests")
        || name.ends_with("TestCase")
}

/// Kinds of definitions that are types a test runner can select by name.
fn type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "struct" | "enum" | "record" | "object" | "actor" | "interface"
    )
}

/// ScalaTest, MUnit, Specs2, ScalaCheck, ZIO Test, Weaver, and uTest
/// supertypes that sbt's test frameworks discover and execute regardless of
/// class-name suffix.
const SCALA_TEST_SUPERTYPES: &[&str] = &[
    // ScalaTest
    "AnyFlatSpec",
    "AsyncFlatSpec",
    "FixtureAnyFlatSpec",
    "FixtureAsyncFlatSpec",
    "FlatSpec",
    "AnyWordSpec",
    "AsyncWordSpec",
    "FixtureAnyWordSpec",
    "FixtureAsyncWordSpec",
    "WordSpec",
    "AnyFreeSpec",
    "AsyncFreeSpec",
    "FixtureAnyFreeSpec",
    "FixtureAsyncFreeSpec",
    "FreeSpec",
    "AnyFunSpec",
    "AsyncFunSpec",
    "FixtureAnyFunSpec",
    "FixtureAsyncFunSpec",
    "FunSpec",
    "AnyFunSuite",
    "AsyncFunSuite",
    "FixtureAnyFunSuite",
    "FixtureAsyncFunSuite",
    "FunSuite",
    "AnyPropSpec",
    "AsyncPropSpec",
    "FixtureAnyPropSpec",
    "FixtureAsyncPropSpec",
    "PropSpec",
    "AnyFeatureSpec",
    "AsyncFeatureSpec",
    "FixtureAnyFeatureSpec",
    "FixtureAsyncFeatureSpec",
    "FeatureSpec",
    "AnyRefSpec",
    "RefSpec",
    "AnyFlatSpecLike",
    "AnyWordSpecLike",
    "AnyFreeSpecLike",
    "AnyFunSpecLike",
    "AnyFunSuiteLike",
    "AnyPropSpecLike",
    "AnyFeatureSpecLike",
    "TestSuite",
    "Suite",
    // MUnit
    "CatsEffectSuite",
    "ScalaCheckSuite",
    "ScalaCheckEffectSuite",
    "DisciplineSuite",
    // Specs2
    "Specification",
    "MutableSpecification",
    "Spec",
    // ScalaCheck
    "Properties",
    // ZIO Test
    "ZIOSpecDefault",
    "ZIOSpec",
    "ZIOSpecAbstract",
    "DefaultRunnableSpec",
    "RunnableSpec",
    // Weaver
    "SimpleIOSuite",
    "IOSuite",
    "MutableIOSuite",
    // MiniTest / uTest
    "SimpleTestSuite",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScalaTok {
    Ident(String),
    Punct(char),
    Newline,
}

/// Strips `//` line comments and nested `/* ... */` block comments from Scala
/// or Java source text while preserving string contents when `strip_strings` is
/// false and replacing string literals with spaces when `strip_strings` is true.
fn strip_scala_comments(text: &str, strip_strings: bool) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < len {
        if block_depth > 0 {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                i += 2;
                out.push(' ');
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                let ch = text[i..].chars().next().unwrap_or(' ');
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < len && bytes[i] != b'\n' {
                let ch = text[i..].chars().next().unwrap_or(' ');
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_depth = 1;
            i += 2;
            out.push(' ');
            continue;
        }
        // Triple-quoted string literal `"""..."""`.
        if bytes[i] == b'"' && bytes.get(i + 1) == Some(&b'"') && bytes.get(i + 2) == Some(&b'"') {
            if strip_strings {
                out.push(' ');
            } else {
                out.push_str("\"\"\"");
            }
            i += 3;
            while i < len {
                if bytes[i] == b'"'
                    && bytes.get(i + 1) == Some(&b'"')
                    && bytes.get(i + 2) == Some(&b'"')
                {
                    if !strip_strings {
                        out.push_str("\"\"\"");
                    }
                    i += 3;
                    break;
                }
                let ch = text[i..].chars().next().unwrap_or(' ');
                if ch == '\n' {
                    out.push('\n');
                } else if !strip_strings {
                    out.push(ch);
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'"' {
            if strip_strings {
                out.push(' ');
            } else {
                out.push('"');
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let ch = text[i + 1..].chars().next().unwrap_or(' ');
                    if !strip_strings {
                        out.push('\\');
                        out.push(ch);
                    }
                    i += 1 + ch.len_utf8();
                    continue;
                }
                let ch = text[i..].chars().next().unwrap_or(' ');
                i += ch.len_utf8();
                if ch == '"' {
                    if !strip_strings {
                        out.push('"');
                    }
                    break;
                }
                if ch == '\n' {
                    out.push('\n');
                    break;
                }
                if !strip_strings {
                    out.push(ch);
                }
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn tokenize_scala_code(text: &str) -> Vec<ScalaTok> {
    let cleaned = strip_scala_comments(text, true);
    let mut tokens = Vec::new();
    let mut chars = cleaned.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\n' {
            tokens.push(ScalaTok::Newline);
        } else if ch.is_whitespace() {
            continue;
        } else if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let mut ident = String::new();
            ident.push(ch);
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' || next == '$' {
                    ident.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(ScalaTok::Ident(ident));
        } else if matches!(
            ch,
            '{' | '}' | '(' | ')' | '[' | ']' | ':' | ',' | '.' | ';' | '='
        ) {
            tokens.push(ScalaTok::Punct(ch));
        }
    }
    tokens
}

fn scan_scala_type_declarations(text: &str) -> (BTreeSet<String>, bool) {
    let tokens = tokenize_scala_code(text);
    let len = tokens.len();
    let mut supertype_classes = BTreeSet::new();
    let mut has_concrete = false;
    let mut i = 0usize;
    let mut is_abstract = false;
    let mut is_package = false;

    let skip_newlines = |idx: &mut usize| {
        while *idx < len && tokens[*idx] == ScalaTok::Newline {
            *idx += 1;
        }
    };
    let skip_balanced = |idx: &mut usize, open: char, close: char| {
        if *idx < len && tokens[*idx] == ScalaTok::Punct(open) {
            let mut depth = 0usize;
            while *idx < len {
                match tokens[*idx] {
                    ScalaTok::Punct(c) if c == open => depth += 1,
                    ScalaTok::Punct(c) if c == close => {
                        depth = depth.saturating_sub(1);
                        *idx += 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    _ => {}
                }
                *idx += 1;
            }
        }
    };

    while i < len {
        match &tokens[i] {
            ScalaTok::Ident(w) if w == "abstract" => {
                is_abstract = true;
                i += 1;
            }
            ScalaTok::Ident(w) if w == "package" => {
                is_package = true;
                i += 1;
            }
            ScalaTok::Ident(w)
                if matches!(
                    w.as_str(),
                    "final"
                        | "sealed"
                        | "case"
                        | "private"
                        | "protected"
                        | "public"
                        | "static"
                        | "implicit"
                        | "open"
                        | "lazy"
                ) =>
            {
                i += 1;
            }
            ScalaTok::Ident(w) if w == "class" || w == "object" => {
                let is_concrete = (w == "class" && !is_abstract) || (w == "object" && !is_package);
                is_abstract = false;
                is_package = false;
                i += 1;
                skip_newlines(&mut i);
                let Some(ScalaTok::Ident(name)) = tokens.get(i).cloned() else {
                    continue;
                };
                i += 1;
                if is_concrete {
                    has_concrete = true;
                }
                // Walk the class/object header (type params, constructor params, extends/with).
                let mut seen_extends = false;
                while i < len {
                    match &tokens[i] {
                        ScalaTok::Punct('{') | ScalaTok::Punct(';') => break,
                        ScalaTok::Punct(':') if seen_extends => break,
                        ScalaTok::Punct('(') => skip_balanced(&mut i, '(', ')'),
                        ScalaTok::Punct('[') => skip_balanced(&mut i, '[', ']'),
                        ScalaTok::Newline => {
                            let mut look = i + 1;
                            skip_newlines(&mut look);
                            let continues = matches!(
                                tokens.get(look),
                                Some(ScalaTok::Ident(kw)) if matches!(kw.as_str(), "extends" | "with" | "derives")
                            ) || matches!(
                                tokens.get(look),
                                Some(ScalaTok::Punct('(' | '[' | ','))
                            );
                            if continues {
                                i = look;
                            } else {
                                break;
                            }
                        }
                        ScalaTok::Ident(kw) if kw == "extends" => {
                            seen_extends = true;
                            i += 1;
                            // Parse `SuperType[...](...) (with|, SuperType[...](...))*`.
                            loop {
                                skip_newlines(&mut i);
                                let mut last_ident = None;
                                while let Some(ScalaTok::Ident(seg)) = tokens.get(i) {
                                    last_ident = Some(seg.clone());
                                    i += 1;
                                    if tokens.get(i) == Some(&ScalaTok::Punct('.')) {
                                        i += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if is_concrete
                                    && let Some(ref sup) = last_ident
                                    && SCALA_TEST_SUPERTYPES.contains(&sup.as_str())
                                {
                                    supertype_classes.insert(name.clone());
                                }
                                while matches!(tokens.get(i), Some(ScalaTok::Punct('[' | '('))) {
                                    if tokens[i] == ScalaTok::Punct('[') {
                                        skip_balanced(&mut i, '[', ']');
                                    } else {
                                        skip_balanced(&mut i, '(', ')');
                                    }
                                }
                                let mut look = i;
                                skip_newlines(&mut look);
                                match tokens.get(look) {
                                    Some(ScalaTok::Ident(w)) if w == "with" => {
                                        i = look + 1;
                                    }
                                    Some(ScalaTok::Punct(',')) => {
                                        i = look + 1;
                                    }
                                    _ => break,
                                }
                            }
                        }
                        ScalaTok::Ident(kw)
                            if matches!(
                                kw.as_str(),
                                "class"
                                    | "object"
                                    | "trait"
                                    | "enum"
                                    | "def"
                                    | "val"
                                    | "var"
                                    | "package"
                                    | "import"
                            ) =>
                        {
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            ScalaTok::Newline => {
                i += 1;
            }
            _ => {
                is_abstract = false;
                is_package = false;
                i += 1;
            }
        }
    }
    (supertype_classes, has_concrete)
}

/// Whether Scala/Java source text declares any concrete (non-abstract) `class`
/// or non-`package` `object` that sbt's test frameworks might discover as a
/// test suite.
pub(crate) fn has_concrete_scala_or_java_type(text: &str) -> bool {
    scan_scala_type_declarations(text).1
}

/// The test classes in `file` the runner's full suite runs, by the names the
/// index records: outermost types that hold an indexed test (for Maven, whose
/// names Surefire includes), or, without indexed tests, whose names follow a
/// test convention (or, for sbt, extend a known Scala test framework base).
/// `Err` names a test the runner cannot select by class, such as a Swift
/// `@Test` function outside any type.
pub fn test_classes(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    file: &str,
) -> std::result::Result<Vec<String>, String> {
    let (types, loose) = file_types(index, file);
    if let Some(name) = loose
        && runner.kind == Kind::Swift
    {
        return Err(format!(
            "{file} has the test {name} outside any type, which a filter by class leaves out"
        ));
    }
    let sbt_supertype_classes = if runner.kind == Kind::Sbt
        && types.iter().any(|(name, facts)| {
            !(facts.tested
                || surefire_class(name)
                || name.ends_with("Spec")
                || name.ends_with("Suite")
                || name.ends_with("Check"))
        }) {
        justless_core::text::read_regular_to_string(&workspace.root.join(file))
            .map(|text| scan_scala_type_declarations(&text).0)
            .unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let classes = types
        .into_iter()
        .filter(|(name, facts)| match runner.kind {
            Kind::Maven => surefire_class(name),
            Kind::Gradle => {
                facts.tested
                    || surefire_class(name)
                    || name.ends_with("Spec")
                    || name.ends_with("IT")
            }
            Kind::Sbt => {
                facts.tested
                    || surefire_class(name)
                    || name.ends_with("Spec")
                    || name.ends_with("Suite")
                    || name.ends_with("Check")
                    || sbt_supertype_classes.contains(name)
            }
            Kind::Dotnet => facts.tested || name.ends_with("Test") || name.ends_with("Tests"),
            _ => facts.tested,
        })
        .map(|(name, _)| name)
        .collect();
    Ok(classes)
}

/// The outermost types in `file` with tests in types nested in them, such
/// as JUnit 5 `@Nested` classes.
pub fn nested_test_holders(index: &Index, file: &str) -> BTreeSet<String> {
    file_types(index, file)
        .0
        .into_iter()
        .filter(|(_, facts)| facts.nested)
        .map(|(name, _)| name)
        .collect()
}

/// Whether the index records a test in a type of `file`.
pub fn holds_indexed_test(index: &Index, file: &str) -> bool {
    file_types(index, file).0.values().any(|facts| facts.tested)
}

/// What the index records about one outermost type.
#[derive(Clone, Copy, Default)]
struct TypeFacts {
    /// It holds an indexed test, directly or in a nested type.
    tested: bool,
    /// A type nested in it holds an indexed test.
    nested: bool,
}

/// The outermost types in `file`, below the namespaces the index records,
/// and the first indexed test outside any type.
fn file_types(index: &Index, file: &str) -> (BTreeMap<String, TypeFacts>, Option<String>) {
    let definitions = &index.definitions;
    let ids = file_definitions(index, file);
    let namespaces: Vec<&str> = ids
        .iter()
        .map(|&id| &definitions[id])
        .filter(|definition| definition.kind == "module")
        .map(justless_graph::map::name)
        .collect();
    // A name below the namespaces the index records: C# `Acme::Calc::Add` is
    // `Calc::Add`.
    let local = |qualified: &'_ str| -> String {
        namespaces
            .iter()
            .filter_map(|namespace| {
                qualified
                    .strip_prefix(namespace)
                    .and_then(|rest| rest.strip_prefix("::"))
            })
            .min_by_key(|rest| rest.len())
            .unwrap_or(qualified)
            .to_owned()
    };
    let mut types = BTreeMap::<String, TypeFacts>::new();
    let mut loose = None;
    for &id in &ids {
        let definition = &definitions[id];
        if matches!(
            definition.kind.as_str(),
            "module" | "file" | "import" | "imports"
        ) {
            continue;
        }
        let name = local(justless_graph::map::name(definition));
        let depth = name.matches("::").count();
        let outer = name.split("::").next().unwrap_or_default().to_owned();
        if depth == 0 && type_kind(&definition.kind) {
            types.entry(outer.clone()).or_default();
        }
        if definition.test {
            if depth > 0 {
                let facts = types.entry(outer).or_default();
                facts.tested = true;
                // `Outer::Inner::test`
                facts.nested |= depth > 1;
            } else if loose.is_none() {
                loose = Some(name);
            }
        }
    }
    (types, loose)
}

/// Whether the runner's full suite runs tests in `file`, for the C#, Java,
/// Kotlin, PHP, Elixir and Swift runners.
pub fn polyglot_collects(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    file: &str,
) -> bool {
    if !runner.contains(file) {
        return false;
    }
    match runner.kind {
        Kind::Maven | Kind::Gradle => {
            jvm_test_source(&runner.root, file)
                && test_classes(workspace, index, runner, file)
                    .is_ok_and(|classes| !classes.is_empty())
        }
        Kind::Sbt => {
            sbt_test_source(&runner.root, file)
                && test_classes(workspace, index, runner, file)
                    .is_ok_and(|classes| !classes.is_empty())
        }
        Kind::Dotnet => {
            file.ends_with(".cs")
                && runner
                    .discovery
                    .dirs
                    .iter()
                    .any(|directory| under(file, directory))
                && test_classes(workspace, index, runner, file)
                    .is_ok_and(|classes| !classes.is_empty())
        }
        Kind::Swift => {
            file.ends_with(".swift")
                && rel_to(file, &runner.root).starts_with("Tests/")
                && test_classes(workspace, index, runner, file)
                    .is_ok_and(|classes| !classes.is_empty())
        }
        Kind::Phpunit => phpunit_collects(&runner.discovery, file),
        Kind::Mix => file.ends_with("_test.exs") && rel_to(file, &runner.root).starts_with("test/"),
        _ => false,
    }
}

/// Whether `file` lies where the runner keeps its tests and their support
/// code: `src/test` for Maven and Gradle, the .NET test projects, PHPUnit's
/// suite directories, ExUnit's `test` and SwiftPM's `Tests` directory.
pub fn in_test_tree(runner: &Runner, file: &str) -> bool {
    if !runner.contains(file) {
        return false;
    }
    let relative = rel_to(file, &runner.root);
    match runner.kind {
        Kind::Maven | Kind::Gradle | Kind::Sbt => relative.starts_with("src/test/"),
        Kind::Dotnet | Kind::Phpunit => runner
            .discovery
            .dirs
            .iter()
            .any(|directory| under(file, directory)),
        Kind::Mix => relative.starts_with("test/"),
        Kind::Swift => relative.starts_with("Tests/"),
        _ => false,
    }
}

/// Whether PHPUnit's configured test suites run `file`: a listed file, or a
/// file with a configured suffix in a suite directory and outside its
/// excludes.
fn phpunit_collects(discovery: &Discovery, file: &str) -> bool {
    if !file.ends_with(".php") {
        return false;
    }
    discovery.files.iter().any(|listed| listed == file)
        || discovery
            .dirs
            .iter()
            .zip(discovery.suffixes.iter())
            .any(|(directory, suffix)| under(file, directory) && file.ends_with(suffix.as_str()))
}

/// Test runners for C#, Java, Kotlin, PHP, Elixir and Swift, found from their
/// project files. Each needs a test file its full suite would run.
fn detect_polyglot(workspace: &Workspace, index: &Index, runners: &mut Vec<Runner>) -> Result<()> {
    let has_jvm_tests = |root: &str| {
        index.files.keys().any(|file| {
            under(file, root)
                && (file.ends_with(".java") || file.ends_with(".kt"))
                && has_test_dir(rel_to(file, root))
        })
    };
    // Maven: the outermost `pom.xml`, with tests under some `src/test`.
    let maven_roots = top_dirs(index, |name| name == "pom.xml");
    for root in &maven_roots {
        if !has_jvm_tests(root) {
            continue;
        }
        let program = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };
        let program = local_wrapper(workspace, root, program).unwrap_or_else(|| "mvn".into());
        let mut runner = Runner::new(Kind::Maven, root.clone(), vec![program, "test".into()]);
        maven_facts(workspace, &mut runner);
        runners.push(runner);
    }
    // Gradle: the outermost settings or build script, with tests under some `src/test`.
    let gradle_roots = top_dirs(index, |name| {
        matches!(
            name,
            "settings.gradle" | "settings.gradle.kts" | "build.gradle" | "build.gradle.kts"
        )
    });
    for root in &gradle_roots {
        if !has_jvm_tests(root) {
            continue;
        }
        if maven_roots.contains(root) {
            bail!(
                "{} has both a Maven pom.xml and a Gradle build; pass the runner after --, e.g. {} test --affected -- ./gradlew test",
                if root.is_empty() { "." } else { root },
                workspace.justless()
            );
        }
        let program = if cfg!(windows) {
            "gradlew.bat"
        } else {
            "gradlew"
        };
        let program = local_wrapper(workspace, root, program).unwrap_or_else(|| "gradle".into());
        let mut runner = Runner::new(Kind::Gradle, root.clone(), vec![program, "test".into()]);
        gradle_facts(workspace, &mut runner);
        runners.push(runner);
    }
    // sbt: the outermost `build.sbt`, with Scala or Java tests under some `src/test`.
    for root in top_dirs(index, |name| name == "build.sbt") {
        let has_sbt_tests = index.files.keys().any(|file| {
            under(file, &root)
                && (file.ends_with(".scala") || file.ends_with(".java"))
                && has_test_dir(rel_to(file, &root))
        });
        if !has_sbt_tests {
            continue;
        }
        let mut runner = Runner::new(Kind::Sbt, root, words(&["sbt", "test"]));
        sbt_facts(workspace, index, &mut runner);
        runners.push(runner);
    }
    detect_dotnet(workspace, index, runners)?;
    // PHPUnit: each configuration file whose suites hold a test file.
    let configs = top_dirs(index, |name| PHPUNIT_CONFIGS.contains(&name));
    for root in configs {
        let program = if cfg!(windows) {
            "vendor/bin/phpunit.bat"
        } else {
            "vendor/bin/phpunit"
        };
        let program = local_wrapper(workspace, &root, program).unwrap_or_else(|| "phpunit".into());
        let mut runner = Runner::new(Kind::Phpunit, root, vec![program]);
        phpunit_facts(workspace, None, &mut runner);
        if runner.error.is_some()
            || index
                .files
                .keys()
                .any(|file| phpunit_collects(&runner.discovery, file))
        {
            runners.push(runner);
        }
    }
    // Mix: the outermost `mix.exs` with a `test/**/*_test.exs`.
    for root in top_dirs(index, |name| name == "mix.exs") {
        let mut runner = Runner::new(Kind::Mix, root, words(&["mix", "test"]));
        let umbrella_tests =
            |file: &str| file.ends_with("_test.exs") && has_test_dir(rel_to(file, &runner.root));
        if index
            .files
            .keys()
            .any(|file| runner.contains(file) && umbrella_tests(file))
        {
            mix_facts(workspace, &mut runner);
            runners.push(runner);
        }
    }
    // Swift: each `Package.swift` with Swift sources under `Tests/`.
    for file in index.files.keys() {
        if basename(file) != "Package.swift" {
            continue;
        }
        let root = parent(file).to_owned();
        if index.files.keys().any(|other| {
            other.ends_with(".swift")
                && under(other, &root)
                && rel_to(other, &root).starts_with("Tests/")
        }) {
            let mut runner = Runner::new(Kind::Swift, root, words(&["swift", "test"]));
            swift_facts(workspace, &mut runner);
            runners.push(runner);
        }
    }
    Ok(())
}

/// Whether a relative path runs through a `test` or `tests` directory, as
/// Maven's `src/test` or a Mix umbrella's `apps/core/test`.
fn has_test_dir(relative: &str) -> bool {
    relative
        .split('/')
        .rev()
        .skip(1)
        .any(|part| part == "test" || part == "tests")
}

/// What the `pom.xml` at the runner root says: a reactor of modules, and
/// Surefire configuration that changes which classes run.
fn maven_facts(workspace: &Workspace, runner: &mut Runner) {
    let pom = join_rel(&runner.root, "pom.xml");
    let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(&pom)) else {
        runner.error = Some(format!("{pom} could not be read"));
        return;
    };
    if text.contains("<modules>") {
        runner.discovery.modules = Some(format!(
            "{pom} lists modules, and -Dtest fails in each module without a selected class"
        ));
    }
    // A parent POM in the repository can configure Surefire for this one.
    let mut texts = vec![(pom.clone(), text)];
    if let Some(parent_pom) = parent_pom(&texts[0].1, &runner.root)
        && let Ok(parent_text) =
            justless_core::text::read_regular_to_string(&workspace.root.join(&parent_pom))
    {
        texts.push((parent_pom, parent_text));
    }
    for (file, text) in &texts {
        if let Some(setting) = surefire_setting(text) {
            runner.discovery.custom = Some(format!(
                "{file} configures Surefire's {setting}, which -Dtest overrides"
            ));
            break;
        }
    }
    if !surefire_runs_nested(&texts) {
        runner.discovery.nested = Some(format!(
            "{pom} does not pin maven-surefire-plugin 3.0.0-M6 or later, the first to run the @Nested classes of a class -Dtest names"
        ));
    }
    // `.mvn/maven.config` adds its options to every command line.
    let config = join_rel(&runner.root, ".mvn/maven.config");
    let text = if runner.selects.is_none() {
        read_config(workspace, &config).unwrap_or_else(|why| {
            runner.unreadable = Some(why);
            None
        })
    } else {
        None
    };
    if let Some(text) = text {
        let words: Vec<&str> = text.split_whitespace().collect();
        let joined = joined_properties(&words, &["-D"]);
        let words: Vec<&str> = joined.iter().map(String::as_str).collect();
        let scan = strict_scan(&words, &MAVEN_OPTIONS, &maven_property);
        runner.selects = scan
            .selects
            .or(scan.unknown)
            .map(|word| format!("{word} in {config}"));
    }
    if runner.selects.is_none()
        && let Ok(text) = std::env::var("MAVEN_ARGS")
    {
        let words: Vec<&str> = text.split_whitespace().collect();
        let joined = joined_properties(&words, &["-D"]);
        let words: Vec<&str> = joined.iter().map(String::as_str).collect();
        let scan = strict_scan(&words, &MAVEN_OPTIONS, &maven_property);
        runner.selects = scan
            .selects
            .or(scan.unknown)
            .map(|word| format!("{word} in MAVEN_ARGS"));
    }
}

/// The repository path of a POM's `<parent>`, from `<relativePath>` or the
/// default `../pom.xml`.
fn parent_pom(text: &str, root: &str) -> Option<String> {
    let parent = text.split("<parent>").nth(1)?.split("</parent>").next()?;
    let relative = parent
        .split("<relativePath>")
        .nth(1)
        .and_then(|rest| rest.split("</relativePath>").next())
        .map_or("../pom.xml", str::trim);
    if relative.is_empty() {
        return None;
    }
    let joined = join_rel(root, relative);
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let path = parts.join("/");
    Some(if path.ends_with(".xml") {
        path
    } else {
        join_rel(&path, "pom.xml")
    })
}

/// A Surefire setting in a POM that changes which test classes run.
/// Whether the POMs pin maven-surefire-plugin at 3.0.0-M6 or later. Earlier
/// versions filter JUnit Platform tests by the class -Dtest names, which
/// drops the tests of its `@Nested` classes.
fn surefire_runs_nested(texts: &[(String, String)]) -> bool {
    let property = |name: &str| {
        texts.iter().find_map(|(_, text)| {
            let open = format!("<{name}>");
            let rest = &text[text.find(&open)? + open.len()..];
            Some(rest[..rest.find('<')?].trim().to_owned())
        })
    };
    for (_, text) in texts {
        for (at, _) in text.match_indices("<artifactId>maven-surefire-plugin</artifactId>") {
            let start = text[..at].rfind("<plugin>").unwrap_or(at);
            let end = text[at..]
                .find("</plugin>")
                .map_or(text.len(), |end| at + end);
            let block = &text[start..end];
            let Some(version) = block
                .split_once("<version>")
                .and_then(|(_, rest)| rest.split_once('<'))
                .map(|(version, _)| version.trim())
            else {
                continue;
            };
            let version = match version
                .strip_prefix("${")
                .and_then(|name| name.strip_suffix('}'))
            {
                Some(name) => property(name).unwrap_or_default(),
                None => version.to_owned(),
            };
            return surefire_version_runs_nested(&version);
        }
    }
    false
}

/// `3.0.0-M6` and later: `3.0.0`, `3.1.2`, `4.0.0-M1`.
fn surefire_version_runs_nested(version: &str) -> bool {
    let (number, qualifier) = version.split_once('-').unwrap_or((version, ""));
    let parts: Vec<u32> = number
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect();
    match parts.as_slice() {
        [major, ..] if *major > 3 => true,
        [3, minor, ..] if *minor > 0 => true,
        [3, 0, patch, ..] if *patch > 0 => true,
        [3, 0, 0] | [3, 0] | [3] => {
            qualifier.is_empty()
                || qualifier
                    .strip_prefix('M')
                    .and_then(|milestone| milestone.parse::<u32>().ok())
                    .is_some_and(|milestone| milestone >= 6)
        }
        _ => false,
    }
}

fn surefire_setting(text: &str) -> Option<&'static str> {
    if text.contains("<testSourceDirectory>") {
        return Some("testSourceDirectory");
    }
    for block in text
        .split("<artifactId>maven-surefire-plugin</artifactId>")
        .skip(1)
    {
        let block = block.split("</plugin>").next().unwrap_or(block);
        for (tag, setting) in [
            ("<includes>", "includes"),
            ("<excludes>", "excludes"),
            ("<includesFile>", "includesFile"),
            ("<excludesFile>", "excludesFile"),
            ("<test>", "test"),
            ("<groups>", "groups"),
            ("<excludedGroups>", "excludedGroups"),
            ("<skipTests>", "skipTests"),
            ("<skip>", "skip"),
            ("<failIfNoSpecifiedTests>", "failIfNoSpecifiedTests"),
            ("<testClassesDirectory>", "testClassesDirectory"),
            ("<dependenciesToScan>", "dependenciesToScan"),
        ] {
            if block.contains(tag) {
                return Some(setting);
            }
        }
    }
    None
}

/// What the Gradle build at the runner root says: other projects it
/// includes, and test filters or source sets a subset could not follow.
fn gradle_facts(workspace: &Workspace, runner: &mut Runner) {
    for name in ["settings.gradle", "settings.gradle.kts"] {
        let file = join_rel(&runner.root, name);
        let text = match read_config(workspace, &file) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(why) => {
                runner.discovery.custom = Some(why);
                continue;
            }
        };
        let includes = text.lines().any(|line| {
            let line = line.trim();
            line.starts_with("include") || line.contains("includeBuild")
        });
        if includes {
            runner.discovery.modules = Some(format!(
                "{file} includes other projects, and --tests fails in each project without a selected class"
            ));
        }
    }
    for name in ["build.gradle", "build.gradle.kts"] {
        let file = join_rel(&runner.root, name);
        let text = match read_config(workspace, &file) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(why) => {
                runner.discovery.custom = Some(why);
                break;
            }
        };
        let custom = [
            "includeTestsMatching",
            "excludeTestsMatching",
            "failOnNoMatchingTests",
            "isFailOnNoMatchingTests",
            "testClassesDirs",
            "sourceSets",
            "srcDir",
            "filter {",
            "filter{",
        ]
        .into_iter()
        .find(|needle| text.contains(needle));
        if let Some(needle) = custom {
            runner.discovery.custom = Some(format!(
                "{file} configures test discovery ({}), which --tests cannot follow",
                needle.trim_end_matches(['{', ' '])
            ));
            break;
        }
    }
}

/// .NET runners: each outermost directory with a solution, or the test
/// project when a repository has one and no solution.
fn detect_dotnet(workspace: &Workspace, index: &Index, runners: &mut Vec<Runner>) -> Result<()> {
    let solution = |name: &str| name.ends_with(".sln") || name.ends_with(".slnx");
    let roots = top_dirs(index, solution);
    for root in &roots {
        let solutions: Vec<&String> = index
            .files
            .keys()
            .filter(|file| parent(file) == root && solution(basename(file)))
            .collect();
        if solutions.len() > 1 {
            bail!(
                "{} holds several .NET solutions; pass the one to test after --, e.g. {} test --affected -- dotnet test {}",
                if root.is_empty() { "." } else { root },
                workspace.justless(),
                basename(solutions[0])
            );
        }
        let projects_here = index
            .files
            .keys()
            .any(|file| parent(file) == root && project_file(basename(file)));
        let mut base = words(&["dotnet", "test"]);
        if projects_here {
            base.push(basename(solutions[0]).to_owned());
        }
        let mut runner = Runner::new(Kind::Dotnet, root.clone(), base);
        dotnet_target(workspace, index, solutions[0], &mut runner);
        if !runner.discovery.dirs.is_empty() || runner.error.is_some() {
            runners.push(runner);
        }
    }
    if !roots.is_empty() {
        return Ok(());
    }
    let tests: Vec<&String> = index
        .files
        .keys()
        .filter(|file| basename(file).ends_with(".csproj") && test_project(workspace, file))
        .collect();
    match tests.as_slice() {
        [] => {}
        [project] => {
            // The runner root holds every project, so a change to the code
            // under test is in scope.
            let projects: Vec<&String> = index
                .files
                .keys()
                .filter(|file| project_file(basename(file)))
                .collect();
            let mut root = parent(project).to_owned();
            for other in projects {
                while !under(other, &root) {
                    root = parent(&root).to_owned();
                }
            }
            let base = vec![
                "dotnet".into(),
                "test".into(),
                rel_to(project, &root).to_owned(),
            ];
            let mut runner = Runner::new(Kind::Dotnet, root, base);
            dotnet_target(workspace, index, project, &mut runner);
            runners.push(runner);
        }
        [first, ..] => bail!(
            "several .NET test projects and no solution; pass the one to test after --, e.g. {} test --affected -- dotnet test {first}",
            workspace.justless()
        ),
    }
    Ok(())
}

fn project_file(name: &str) -> bool {
    name.ends_with(".csproj") || name.ends_with(".fsproj") || name.ends_with(".vbproj")
}

/// Whether a project file builds a test project: it references the test SDK
/// or a test framework, or says so.
fn test_project(workspace: &Workspace, project: &str) -> bool {
    let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(project))
    else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    !lower.contains("<istestproject>false")
        && [
            "microsoft.net.test.sdk",
            "<istestproject>true",
            "mstest.sdk",
            "xunit.v3",
            "tunit",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Whether a project or build file runs tests on Microsoft.Testing.Platform
/// rather than VSTest. Its frameworks read `--filter` differently, or not
/// at all, and it fails a run that matched no test.
fn testing_platform(workspace: &Workspace, file: &str) -> bool {
    let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(file)) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    [
        "tunit",
        "microsoft.testing.platform",
        "<enablemstestrunner>true",
        "<enablenunitrunner>true",
        "<usemicrosofttestingplatformrunner>true",
        "<testingplatformdotnettestsupport>true",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || (lower.contains("mstest.sdk") && !lower.contains("<usevstest>true"))
}

/// The test projects a `dotnet test` target runs: a solution's test projects
/// or one project, as directories in `runner.discovery.dirs`.
fn dotnet_target(workspace: &Workspace, index: &Index, target: &str, runner: &mut Runner) {
    let projects: Vec<String> = if target.ends_with(".sln") || target.ends_with(".slnx") {
        let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(target))
        else {
            runner.error = Some(format!("{target} could not be read"));
            return;
        };
        solution_projects(&text)
            .into_iter()
            .map(|path| join_rel(parent(target), &path))
            .collect()
    } else {
        vec![target.to_owned()]
    };
    for project in &projects {
        if !index.files.contains_key(project) {
            continue;
        }
        if !project.ends_with(".csproj") {
            if test_project(workspace, project) {
                runner.discovery.custom = Some(format!(
                    "{project} is an F# or Visual Basic test project, which Justless does not index"
                ));
            }
            continue;
        }
        if test_project(workspace, project) {
            runner.discovery.dirs.push(parent(project).to_owned());
            if testing_platform(workspace, project) {
                runner.discovery.custom = Some(format!(
                    "{project} runs its tests on Microsoft.Testing.Platform, whose filter options depend on the test framework"
                ));
            }
        }
    }
    // Directory-wide build files can turn projects into test projects.
    for file in index.files.keys() {
        let name = basename(file);
        if (name == "Directory.Build.props" || name == "Directory.Build.targets")
            && under(file, &runner.root)
        {
            if contains(workspace, file, "IsTestProject")
                || contains(workspace, file, "Microsoft.NET.Test.Sdk")
            {
                runner.discovery.custom = Some(format!(
                    "{file} sets up test projects, which Justless does not follow"
                ));
            } else if testing_platform(workspace, file) {
                runner.discovery.custom = Some(format!(
                    "{file} runs tests on Microsoft.Testing.Platform, whose filter options depend on the test framework"
                ));
            }
        }
    }
    // Microsoft.Testing.Platform passes --filter to each framework, whose
    // filter languages differ.
    for name in ["global.json", "dotnet.config"] {
        let file = join_rel(&runner.root, name);
        match read_config(workspace, &file) {
            Ok(Some(text)) if text.contains("Microsoft.Testing.Platform") => {
                runner.discovery.custom = Some(format!(
                    "{file} selects Microsoft.Testing.Platform, whose filter options depend on the test framework"
                ));
            }
            Ok(_) => {}
            Err(why) => runner.discovery.custom = Some(why),
        }
    }
}

/// Project paths a `.sln` or `.slnx` lists, with `/` separators.
fn solution_projects(text: &str) -> Vec<String> {
    let mut projects = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        // `.sln`: Project("{GUID}") = "Name", "path\Name.csproj", "{GUID}"
        if line.starts_with("Project(") {
            if let Some(path) = line.split('"').nth(5) {
                projects.push(path.replace('\\', "/"));
            }
        } else if line.starts_with("<Project ")
            && let Some(rest) = line.split("Path=\"").nth(1)
            && let Some(path) = rest.split('"').next()
        {
            // `.slnx`: <Project Path="path/Name.csproj" />
            projects.push(path.replace('\\', "/"));
        }
    }
    projects.retain(|path| project_file(basename(path)));
    projects
}

/// PHPUnit's configuration files, in the order it looks for them.
const PHPUNIT_CONFIGS: &[&str] = &["phpunit.xml", "phpunit.xml.dist", "phpunit.dist.xml"];

/// Reads PHPUnit's configuration: the test suites it runs, as directories with
/// a suffix and single files. A suite PHPUnit filters in ways Justless does not
/// follow, such as glob patterns or PHP versions, is custom configuration.
fn phpunit_facts(workspace: &Workspace, config: Option<&str>, runner: &mut Runner) {
    let file = match config {
        Some(config) => join_rel(&runner.root, config),
        None => match PHPUNIT_CONFIGS
            .iter()
            .map(|name| join_rel(&runner.root, name))
            .find(|file| workspace.root.join(file).is_file())
        {
            Some(file) => file,
            None => {
                runner.error = Some(format!(
                    "no phpunit.xml or phpunit.xml.dist in {}",
                    if runner.root.is_empty() {
                        "."
                    } else {
                        &runner.root
                    }
                ));
                return;
            }
        },
    };
    let Ok(resolved) = workspace.source_path(&file) else {
        runner.error = Some(format!("{file} is outside the workspace"));
        return;
    };
    let Ok(text) = justless_core::text::read_regular_to_string(&resolved) else {
        runner.error = Some(format!("{file} could not be read"));
        return;
    };
    let directory = parent(&file).to_owned();
    let default_suite = xml_attribute(&text, "phpunit", "defaultTestSuite");
    let Some(suites) = text
        .split("<testsuites>")
        .nth(1)
        .and_then(|rest| rest.split("</testsuites>").next())
    else {
        runner.error = Some(format!("{file} configures no <testsuites>"));
        return;
    };
    for suite in suites.split("<testsuite").skip(1) {
        let (open, body) = suite.split_once('>').unwrap_or((suite, ""));
        let body = body.split("</testsuite>").next().unwrap_or(body);
        if let Some(default) = &default_suite {
            let name = attribute(open, "name").unwrap_or_default();
            if !default.split(',').any(|wanted| wanted.trim() == name) {
                continue;
            }
        }
        if body.contains("<exclude") {
            runner.discovery.custom = Some(format!("{file} excludes paths from a test suite"));
        }
        for element in body.split('<').skip(1) {
            let Some((tag, rest)) = element.split_once(['>', ' ']) else {
                continue;
            };
            if !matches!(tag, "directory" | "file") {
                continue;
            }
            let (attributes, value) = rest.split_once('>').unwrap_or(("", rest));
            let attributes = if element.starts_with(&format!("{tag}>")) {
                ""
            } else {
                attributes
            };
            let value = if element.starts_with(&format!("{tag}>")) {
                rest
            } else {
                value
            };
            let value = value.trim().trim_start_matches("./").trim_end_matches('/');
            if value.contains(['*', '?', '[', '{'])
                || attributes.contains("phpVersion")
                || attribute(attributes, "prefix").is_some_and(|prefix| !prefix.is_empty())
            {
                runner.discovery.custom = Some(format!(
                    "{file} selects suite files by pattern or PHP version"
                ));
                continue;
            }
            let path = join_rel(&directory, value);
            if tag == "file" {
                runner.discovery.files.push(path);
            } else {
                let suffix = attribute(attributes, "suffix").unwrap_or_else(|| "Test.php".into());
                runner.discovery.dirs.push(path);
                runner.discovery.suffixes.push(suffix);
            }
        }
    }
    if runner.discovery.dirs.is_empty() && runner.discovery.files.is_empty() {
        runner.error = Some(format!("{file} lists no test directory or file"));
    }
}

/// An attribute of the first `<element ...>` in an XML text.
fn xml_attribute(text: &str, element: &str, name: &str) -> Option<String> {
    let open = text.split(&format!("<{element}")).nth(1)?;
    let open = open.split('>').next()?;
    attribute(open, name)
}

/// An attribute in the text of an opening tag.
fn attribute(open: &str, name: &str) -> Option<String> {
    let mut rest = open;
    while let Some(at) = rest.find(name) {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + name.len()..];
        if before.is_none_or(char::is_whitespace)
            && let Some(value) = after.trim_start().strip_prefix('=')
        {
            let value = value.trim_start();
            let quote = value.chars().next()?;
            if quote == '"' || quote == '\'' {
                return value[1..].split(quote).next().map(str::to_owned);
            }
        }
        rest = after;
    }
    None
}

/// What `mix.exs` says: an umbrella of apps, and test paths or patterns
/// other than ExUnit's `test/**/*_test.exs`.
fn mix_facts(workspace: &Workspace, runner: &mut Runner) {
    let file = join_rel(&runner.root, "mix.exs");
    let Ok(resolved) = workspace.source_path(&file) else {
        runner.error = Some(format!("{file} is outside the workspace"));
        return;
    };
    let Ok(text) = justless_core::text::read_regular_to_string(&resolved) else {
        runner.error = Some(format!("{file} could not be read"));
        return;
    };
    if text.contains("apps_path") {
        runner.discovery.modules = Some(format!(
            "{file} is an umbrella project, whose apps run their own tests"
        ));
    }
    if let Some(setting) = [
        "test_paths",
        "test_pattern",
        "test_load_filters",
        "test_ignore_filters",
        "test_elixirc_options",
    ]
    .into_iter()
    .find(|setting| text.contains(setting))
    {
        runner.discovery.custom = Some(format!("{file} sets {setting}"));
    }
}

/// What `Package.swift` says: test targets with sources other than
/// `Tests/<Target>`.
fn swift_facts(workspace: &Workspace, runner: &mut Runner) {
    let file = join_rel(&runner.root, "Package.swift");
    let Ok(resolved) = workspace.source_path(&file) else {
        runner.error = Some(format!("{file} is outside the workspace"));
        return;
    };
    let Ok(text) = justless_core::text::read_regular_to_string(&resolved) else {
        runner.error = Some(format!("{file} could not be read"));
        return;
    };
    // Local package dependencies also say `path:`; target layout is what counts.
    let targets = text.replace(".package(path:", ".package(");
    if let Some(setting) = ["path:", "sources:", "exclude:"]
        .into_iter()
        .find(|setting| targets.contains(setting))
    {
        runner.discovery.custom = Some(format!(
            "{file} sets a target's {}, so its tests may not live under Tests/<Target>",
            setting.trim_end_matches(':')
        ));
    }
}

/// Counts distinct sbt project definitions (`Project(...)`, `= project`,
/// `= (project`, `project in file(...)`, `project.in(file(...))`) without
/// double-counting `= project in file(...)`.
fn sbt_project_defs(text: &str) -> usize {
    let tokens: Vec<ScalaTok> = tokenize_scala_code(text)
        .into_iter()
        .filter(|tok| *tok != ScalaTok::Newline)
        .collect();
    let len = tokens.len();
    let mut count = 0usize;
    for i in 0..len {
        match &tokens[i] {
            ScalaTok::Ident(w) if w == "Project" => {
                if tokens.get(i + 1) == Some(&ScalaTok::Punct('(')) {
                    count += 1;
                }
            }
            ScalaTok::Ident(w) if w == "project" => {
                let mut prev = i;
                while prev > 0 && tokens[prev - 1] == ScalaTok::Punct('(') {
                    prev -= 1;
                }
                let preceded_by_eq = prev > 0 && tokens[prev - 1] == ScalaTok::Punct('=');
                let followed_by_in_file = matches!(
                    (tokens.get(i + 1), tokens.get(i + 2), tokens.get(i + 3)),
                    (
                        Some(ScalaTok::Ident(in_kw)),
                        Some(ScalaTok::Ident(file_kw)),
                        Some(ScalaTok::Punct('('))
                    ) if in_kw == "in" && file_kw == "file"
                ) || matches!(
                    (
                        tokens.get(i + 1),
                        tokens.get(i + 2),
                        tokens.get(i + 3),
                        tokens.get(i + 4),
                        tokens.get(i + 5)
                    ),
                    (
                        Some(ScalaTok::Punct('.')),
                        Some(ScalaTok::Ident(in_kw)),
                        Some(ScalaTok::Punct('(')),
                        Some(ScalaTok::Ident(file_kw)),
                        Some(ScalaTok::Punct('('))
                    ) if in_kw == "in" && file_kw == "file"
                );
                if preceded_by_eq || followed_by_in_file {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    count
}

/// What `*.sbt` in `runner.root` and `project/*.scala` say: subproject
/// aggregation / multi-project layouts and custom test source directories or
/// test filters that `testOnly` cannot follow.
fn sbt_facts(workspace: &Workspace, index: &Index, runner: &mut Runner) {
    let mut config_files = BTreeSet::<String>::new();
    let root_dir = if runner.root.is_empty() {
        workspace.root.clone()
    } else {
        workspace.root.join(&runner.root)
    };
    if let Ok(entries) = fs::read_dir(&root_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && name.ends_with(".sbt")
                && entry.file_type().is_ok_and(|ft| !ft.is_dir())
            {
                config_files.insert(join_rel(&runner.root, name));
            }
        }
    }
    let project_rel = join_rel(&runner.root, "project");
    let project_dir = workspace.root.join(&project_rel);
    if let Ok(entries) = fs::read_dir(&project_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && (name.ends_with(".scala") || name.ends_with(".sbt"))
                && entry.file_type().is_ok_and(|ft| !ft.is_dir())
            {
                config_files.insert(join_rel(&project_rel, name));
            }
        }
    }
    for f in index.files.keys() {
        if !under(f, &runner.root) {
            continue;
        }
        let rel = rel_to(f, &runner.root);
        if (!rel.contains('/') && rel.ends_with(".sbt"))
            || (rel.starts_with("project/")
                && !rel.starts_with("project/target/")
                && !rel.contains("/target/")
                && (rel.ends_with(".scala") || rel.ends_with(".sbt")))
        {
            config_files.insert(f.clone());
        }
    }

    let build_sbt = join_rel(&runner.root, "build.sbt");
    if config_files.is_empty() {
        runner.error = Some(format!("no {build_sbt} found"));
        return;
    }

    let mut total_project_defs = 0usize;
    let mut aggregate_file = None::<String>;
    let mut project_file = None::<String>;

    for cfg_file in &config_files {
        let text = match read_config(workspace, cfg_file) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(why) => {
                runner.unreadable = Some(why);
                return;
            }
        };
        let uncommented = strip_scala_comments(&text, false);
        let defs = sbt_project_defs(&text);
        if defs > 0 {
            total_project_defs += defs;
            if project_file.is_none() {
                project_file = Some(cfg_file.clone());
            }
        }
        if aggregate_file.is_none()
            && (uncommented.contains(".aggregate(") || uncommented.contains("aggregate ("))
        {
            aggregate_file = Some(cfg_file.clone());
        }
        if runner.discovery.custom.is_none()
            && let Some(setting) = [
                "Tests.Filter",
                "Tests.Exclude",
                "unmanagedSourceDirectories",
                "scalaSource",
                "testGrouping",
                "testFilter",
                "IntegrationTest",
            ]
            .into_iter()
            .find(|needle| uncommented.contains(needle))
        {
            runner.discovery.custom = Some(format!(
                "{cfg_file} configures {setting}, which sbt testOnly cannot follow statically"
            ));
        }
    }

    let has_nested_test_tree = index.files.keys().any(|f| {
        under(f, &runner.root) && (f.ends_with(".scala") || f.ends_with(".java")) && {
            let rel = rel_to(f, &runner.root);
            !rel.starts_with("src/test/") && rel.contains("/src/test/")
        }
    });
    if aggregate_file.is_some() || total_project_defs > 1 || has_nested_test_tree {
        let source = aggregate_file
            .or(project_file)
            .unwrap_or_else(|| build_sbt.clone());
        runner.discovery.modules = Some(format!(
            "{source} defines multiple subprojects, whose testOnly scope depends on project aggregation"
        ));
    }
}

/// Whether any `CMakeLists.txt` under `root` enables or declares CTest tests.
fn cmake_has_tests(workspace: &Workspace, index: &Index, root: &str) -> bool {
    index.files.keys().any(|file| {
        basename(file) == "CMakeLists.txt" && under(file, root) && {
            let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(file))
            else {
                return false;
            };
            text.lines().any(|raw| {
                let line = raw.split('#').next().unwrap_or("").to_ascii_lowercase();
                let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                compact.contains("enable_testing(")
                    || compact.contains("include(ctest)")
                    || compact.contains("add_test(")
                    || compact.contains("gtest_discover_tests(")
                    || compact.contains("catch_discover_tests(")
            })
        }
    })
}

/// How a strict command-line scan counts each option.
struct Options {
    /// Options that do not change which tests run.
    plain: &'static [&'static str],
    /// Options that take a value, separately or after `=`, and do not change
    /// which tests run.
    values: &'static [&'static str],
    /// Options that select tests and take a value. Any other option
    /// Justless does not list counts as selecting tests.
    select_values: &'static [&'static str],
    /// Modes that run no tests, or none a subset can follow.
    unknown: &'static [&'static str],
}

/// What a strict scan found.
#[derive(Default)]
struct Scan<'a> {
    /// The first word that selects tests, or an option Justless does not know.
    selects: Option<String>,
    /// A mode that runs no tests, or none a subset can follow.
    unknown: Option<String>,
    /// Words that are neither options nor their values, in order.
    positional: Vec<&'a str>,
}

/// How a runner-specific rule counts an option, before the lists do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
    Plain,
    Value,
    Selects,
    Unknown,
}

/// Scans a polyglot runner's options strictly: an option Justless does not
/// know counts as selecting, so the command runs as written.
fn strict_scan<'a>(
    tail: &[&'a str],
    options: &Options,
    special: &dyn Fn(&str) -> Option<Word>,
) -> Scan<'a> {
    let mut scan = Scan::default();
    let mut words = tail.iter();
    while let Some(&word) = words.next() {
        if word == "--" {
            if words.len() > 0 && scan.selects.is_none() {
                scan.selects = Some("--".into());
            }
            break;
        }
        let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
        let inline = word.contains('=');
        let verdict = special(word).unwrap_or_else(|| {
            if !word.starts_with('-') || word == "-" || options.plain.contains(&flag) {
                Word::Plain
            } else if options.values.contains(&flag) {
                Word::Value
            } else if options.unknown.contains(&flag) {
                Word::Unknown
            } else if options.select_values.contains(&flag) {
                if !inline {
                    words.next();
                }
                Word::Selects
            } else {
                Word::Selects
            }
        });
        match verdict {
            Word::Plain if !word.starts_with('-') || word == "-" => scan.positional.push(word),
            Word::Plain => {}
            Word::Value => {
                if !inline {
                    words.next();
                }
            }
            Word::Selects => {
                if scan.selects.is_none() {
                    scan.selects = Some(word.to_owned());
                }
            }
            Word::Unknown => {
                if scan.unknown.is_none() {
                    scan.unknown = Some(flag.to_owned());
                }
            }
        }
    }
    scan
}

const DOTNET_OPTIONS: Options = Options {
    plain: &[
        "--no-build",
        "--no-restore",
        "--nologo",
        "--blame",
        "--blame-crash",
        "--blame-crash-collect-always",
        "--blame-hang",
        "--interactive",
        "--no-dependencies",
        "--force",
        "--disable-build-servers",
        "--ucr",
        "--use-current-runtime",
        "--tl",
        "-tl",
    ],
    values: &[
        "-c",
        "--configuration",
        "-f",
        "--framework",
        "-r",
        "--runtime",
        "-a",
        "--arch",
        "--os",
        "-o",
        "--output",
        "-d",
        "--diag",
        "--results-directory",
        "--collect",
        "-v",
        "--verbosity",
        "-l",
        "--logger",
        "--blame-crash-dump-type",
        "--blame-hang-dump-type",
        "--blame-hang-timeout",
        "--test-adapter-path",
        "-e",
        "--environment",
        "--artifacts-path",
    ],
    select_values: &["--filter", "-s", "--settings"],
    unknown: &["-t", "--list-tests", "-h", "--help", "-?"],
};

/// `dotnet test`: options before `--`, one project, solution or directory.
fn dotnet_command(
    workspace: &Workspace,
    index: &Index,
    cwd: &str,
    base: Vec<String>,
    tail: &[&str],
) -> Runner {
    let scan = strict_scan(tail, &DOTNET_OPTIONS, &|word| {
        // MSBuild properties can carry `VSTestTestCaseFilter`, so a property
        // narrows the suite as far as Justless knows.
        let lower = word.to_ascii_lowercase();
        (lower.starts_with("-p:")
            || lower.starts_with("--property:")
            || lower.starts_with("/p:")
            || lower.starts_with("/property:"))
        .then_some(Word::Selects)
    });
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("dotnet test {mode}"));
    }
    let mut selects = scan.selects;
    let target = match scan.positional.as_slice() {
        [] => None,
        [one] => Some(*one),
        [_, second, ..] => {
            selects.get_or_insert_with(|| (*second).to_owned());
            None
        }
    };
    if let Some(target) = target
        && (target.ends_with(".dll") || target.ends_with(".exe"))
    {
        selects.get_or_insert_with(|| target.to_owned());
    }
    let mut runner = Runner::with_selects(Kind::Dotnet, cwd, base, selects);
    if runner.selects.is_some() {
        return runner;
    }
    let target = target.map(|target| join_rel(cwd, target.trim_end_matches(['/', '\\'])));
    // `dotnet test` finds the one project or solution in its directory.
    let file = match target {
        Some(target)
            if project_file(basename(&target))
                || target.ends_with(".sln")
                || target.ends_with(".slnx") =>
        {
            Some(target)
        }
        directory => {
            let directory = directory.unwrap_or_else(|| cwd.to_owned());
            let found: Vec<&String> = index
                .files
                .keys()
                .filter(|file| {
                    parent(file) == directory
                        && (project_file(basename(file))
                            || basename(file).ends_with(".sln")
                            || basename(file).ends_with(".slnx"))
                })
                .collect();
            match found.as_slice() {
                [one] => Some((*one).clone()),
                [] => {
                    runner.error = Some(format!(
                        "no project or solution file in {}",
                        if directory.is_empty() {
                            "."
                        } else {
                            &directory
                        }
                    ));
                    None
                }
                _ => {
                    runner.error = Some(format!(
                        "{} holds several project or solution files",
                        if directory.is_empty() {
                            "."
                        } else {
                            &directory
                        }
                    ));
                    None
                }
            }
        }
    };
    if let Some(file) = file {
        dotnet_target(workspace, index, &file, &mut runner);
    }
    runner
}

const MAVEN_OPTIONS: Options = Options {
    plain: &[
        "-B",
        "--batch-mode",
        "-q",
        "--quiet",
        "-e",
        "--errors",
        "-X",
        "--debug",
        "-o",
        "--offline",
        "-U",
        "--update-snapshots",
        "-nsu",
        "--no-snapshot-updates",
        "-ntp",
        "--no-transfer-progress",
        "-C",
        "--strict-checksums",
        "-c",
        "--lax-checksums",
        "-fae",
        "--fail-at-end",
        "-ff",
        "--fail-fast",
        "-fn",
        "--fail-never",
        "-V",
        "--show-version",
    ],
    values: &[
        "-s",
        "--settings",
        "-gs",
        "--global-settings",
        "-t",
        "--toolchains",
        "-gt",
        "--global-toolchains",
        "-T",
        "--threads",
        "-b",
        "--builder",
        "-P",
        "--activate-profiles",
        "--color",
    ],
    select_values: &["-pl", "--projects", "-rf", "--resume-from", "-f", "--file"],
    unknown: &[
        "-v",
        "--version",
        "-h",
        "--help",
        "-l",
        "--log-file",
        "-emp",
        "--encrypt-master-password",
        "-ep",
        "--encrypt-password",
    ],
};

/// Maven `-D` properties: those of Surefire and test selection narrow the
/// suite; others, such as `-Dmaven.repo.local=…`, do not.
/// `-D name=value` as the one word `-Dname=value`, so the property is judged
/// by its name.
fn joined_properties(tail: &[&str], flags: &[&str]) -> Vec<String> {
    let mut words = Vec::with_capacity(tail.len());
    let mut iter = tail.iter().peekable();
    while let Some(&word) = iter.next() {
        match iter.peek() {
            Some(next) if flags.contains(&word) && !next.starts_with('-') => {
                words.push(format!("{word}{next}"));
                iter.next();
            }
            _ => words.push(word.to_owned()),
        }
    }
    words
}
fn maven_property(word: &str) -> Option<Word> {
    // `-Pci` and `-T4` carry their value in the same word.
    if word.len() > 2 && (word.starts_with("-P") || word.starts_with("-T")) {
        return Some(Word::Plain);
    }
    let property = word.strip_prefix("-D")?;
    if property.is_empty() {
        // Bare `-D` that could not be joined with a non-flag argument: treat as
        // selecting so a following `-Dtest=…` is never swallowed as a plain value.
        return Some(Word::Selects);
    }
    let name = property.split_once('=').map_or(property, |(name, _)| name);
    let selects = matches!(
        name,
        "test"
            | "it.test"
            | "groups"
            | "excludedGroups"
            | "skipTests"
            | "skip"
            | "failIfNoTests"
            | "failIfNoSpecifiedTests"
    ) || ["surefire.", "failsafe.", "maven.test.", "junit."]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    Some(if selects { Word::Selects } else { Word::Plain })
}

/// `mvn` or `./mvnw`: the `test` phase, alone or after `clean`.
fn maven_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let joined = joined_properties(tail, &["-D"]);
    let words: Vec<&str> = joined.iter().map(String::as_str).collect();
    let scan = strict_scan(&words, &MAVEN_OPTIONS, &maven_property);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("mvn {mode}"));
    }
    let goals = scan.positional;
    if goals.last() != Some(&"test") || goals.iter().any(|goal| !matches!(*goal, "clean" | "test"))
    {
        let goals = if goals.is_empty() {
            "without the test phase".to_owned()
        } else {
            goals.join(" ")
        };
        return Runner::unknown(cwd, base, format!("mvn {goals}"));
    }
    let mut runner = Runner::with_selects(Kind::Maven, cwd, base, scan.selects);
    if runner.selects.is_none() {
        maven_facts(workspace, &mut runner);
    }
    runner
}

const GRADLE_OPTIONS: Options = Options {
    plain: &[
        "-q",
        "--quiet",
        "-w",
        "--warn",
        "-i",
        "--info",
        "-d",
        "--debug",
        "-s",
        "--stacktrace",
        "-S",
        "--full-stacktrace",
        "--scan",
        "--no-scan",
        "--build-cache",
        "--no-build-cache",
        "--configuration-cache",
        "--no-configuration-cache",
        "--configure-on-demand",
        "--no-configure-on-demand",
        "--parallel",
        "--no-parallel",
        "--daemon",
        "--no-daemon",
        "--offline",
        "--refresh-dependencies",
        "--rerun-tasks",
        "--continue",
        "--watch-fs",
        "--no-watch-fs",
        "--profile",
        "--fail-fast",
        "--rerun",
        "-a",
        "--no-rebuild",
    ],
    values: &[
        "--max-workers",
        "-g",
        "--gradle-user-home",
        "--project-cache-dir",
        "--console",
        "--warning-mode",
        "--priority",
        "--dependency-verification",
    ],
    select_values: &[
        "--tests",
        "-x",
        "--exclude-task",
        "-p",
        "--project-dir",
        "-b",
        "--build-file",
        "-c",
        "--settings-file",
        "-I",
        "--init-script",
        "--include-build",
    ],
    unknown: &[
        "-t",
        "--continuous",
        "-m",
        "--dry-run",
        "--status",
        "--stop",
        "-h",
        "--help",
        "-?",
        "-v",
        "--version",
        "--debug-jvm",
        "--write-locks",
        "--update-locks",
        "-M",
        "--write-verification-metadata",
        "--export-keys",
    ],
};

/// Gradle `-D` and `-P` properties change no test selection, except the old
/// `-Dtest.single`.
fn gradle_property(word: &str) -> Option<Word> {
    let property = word
        .strip_prefix("-D")
        .or_else(|| word.strip_prefix("-P"))?;
    if property.is_empty() {
        return Some(Word::Selects);
    }
    Some(if property.starts_with("test.") {
        Word::Selects
    } else {
        Word::Plain
    })
}

/// Index of the positional `test` task in a Gradle command's `argv`, skipping
/// any option values that happen to be spelled `"test"` (such as
/// `--project-cache-dir test`).
pub fn gradle_test_task_index(argv: &[String]) -> Option<usize> {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let unwrapped = justless_shell::filters::unwrap_tool(&words);
    let start = words.len().saturating_sub(unwrapped.len()) + 1;
    let mut index = start;
    while index < words.len() {
        let word = words[index];
        if word == "--" {
            break;
        }
        let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
        let inline = word.contains('=');
        if word == "-D" || word == "-P" {
            index += 2;
            continue;
        }
        if GRADLE_OPTIONS.values.contains(&flag) || GRADLE_OPTIONS.select_values.contains(&flag) {
            index += if inline { 1 } else { 2 };
            continue;
        }
        if word == "test" {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// `gradle` or `./gradlew`: the `test` task, alone or after `clean`.
fn gradle_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let joined = joined_properties(tail, &["-D", "-P"]);
    let words: Vec<&str> = joined.iter().map(String::as_str).collect();
    let scan = strict_scan(&words, &GRADLE_OPTIONS, &gradle_property);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("gradle {mode}"));
    }
    let tasks = scan.positional;
    let mut selects = scan.selects;
    if let Some(path) = tasks.iter().find(|task| task.contains(':')) {
        // A task path such as `:app:test` runs one project's tests.
        selects.get_or_insert_with(|| (*path).to_owned());
    } else if tasks.iter().filter(|task| **task == "test").count() != 1
        || tasks
            .iter()
            .any(|task| !matches!(*task, "clean" | "cleanTest" | "test"))
    {
        let tasks = if tasks.is_empty() {
            "without the test task".to_owned()
        } else {
            tasks.join(" ")
        };
        return Runner::unknown(cwd, base, format!("gradle {tasks}"));
    }
    let mut runner = Runner::with_selects(Kind::Gradle, cwd, base, selects);
    if runner.selects.is_none() {
        gradle_facts(workspace, &mut runner);
    }
    runner
}

const PHPUNIT_OPTIONS: Options = Options {
    plain: &[
        "--no-coverage",
        "--no-logging",
        "--no-extensions",
        "--no-progress",
        "--testdox",
        "--testdox-summary",
        "--debug",
        "--colors",
        "--coverage-text",
        "--stop-on-defect",
        "--stop-on-error",
        "--stop-on-failure",
        "--stop-on-warning",
        "--stop-on-risky",
        "--stop-on-skipped",
        "--stop-on-incomplete",
        "--stop-on-deprecation",
        "--stop-on-notice",
        "--fail-on-warning",
        "--fail-on-risky",
        "--fail-on-deprecation",
        "--fail-on-phpunit-deprecation",
        "--fail-on-notice",
        "--fail-on-skipped",
        "--fail-on-incomplete",
        "--fail-on-empty-test-suite",
        "--disallow-test-output",
        "--enforce-time-limit",
        "--strict-coverage",
        "--strict-global-state",
        "--display-incomplete",
        "--display-skipped",
        "--display-deprecations",
        "--display-phpunit-deprecations",
        "--display-errors",
        "--display-notices",
        "--display-warnings",
        "--display-all-issues",
        "--do-not-cache-result",
        "--cache-result",
        "--process-isolation",
        "--globals-backup",
        "--static-backup",
        "--reverse-list",
        "--random-order",
        "--resolve-dependencies",
        "--ignore-dependencies",
        "--path-coverage",
        "--disable-coverage-ignore",
        "--ignore-baseline",
        "--no-interaction",
        "-v",
        "--verbose",
        "--dont-report-useless-tests",
    ],
    values: &[
        "--bootstrap",
        "--cache-directory",
        "--cache-result-file",
        "--coverage-clover",
        "--coverage-cobertura",
        "--coverage-crap4j",
        "--coverage-html",
        "--coverage-php",
        "--coverage-xml",
        "--coverage-filter",
        "--log-junit",
        "--log-teamcity",
        "--log-events-text",
        "--log-events-verbose-text",
        "--testdox-html",
        "--testdox-text",
        "--columns",
        "--order-by",
        "--random-order-seed",
        "--include-path",
        "-d",
        "--default-time-limit",
        "--use-baseline",
    ],
    select_values: &[
        "--filter",
        "--testsuite",
        "--exclude-testsuite",
        "--group",
        "--exclude-group",
        "--covers",
        "--uses",
        "--test-suffix",
        "--exclude-filter",
    ],
    unknown: &[
        "--list-groups",
        "--list-suites",
        "--list-tests",
        "--list-tests-xml",
        "--list-test-files",
        "--version",
        "--help",
        "-h",
        "--check-version",
        "--generate-configuration",
        "--migrate-configuration",
        "--atleast-version",
        "--generate-baseline",
        "--warm-coverage-cache",
        "--teamcity",
        "--no-output",
        "--no-results",
    ],
};

/// `phpunit`, `./vendor/bin/phpunit` or `php vendor/bin/phpunit`. A path on
/// the command line selects; `-c` names the configuration to read.
fn phpunit_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let mut config = None;
    let mut missing_config = None;
    let mut words = tail.iter().peekable();
    let mut rest = Vec::new();
    while let Some(&word) = words.next() {
        if word == "--" {
            rest.push(word);
            rest.extend(words);
            break;
        }
        if word == "-c" || word == "--configuration" {
            match words.next() {
                Some(value) => config = Some((*value).to_owned()),
                None => missing_config = Some(word.to_owned()),
            }
        } else if let Some(value) = word.strip_prefix("--configuration=") {
            config = Some(value.to_owned());
        } else {
            rest.push(word);
        }
    }
    let scan = strict_scan(&rest, &PHPUNIT_OPTIONS, &|_| None);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("phpunit {mode}"));
    }
    let selects = missing_config
        .or(scan.selects)
        .or_else(|| scan.positional.first().map(|path| (*path).to_owned()));
    let mut runner = Runner::with_selects(Kind::Phpunit, cwd, base, selects);
    if runner.selects.is_none() {
        // A configuration given as a directory holds the usual file names.
        let config = config.map(|config| {
            let joined = join_rel(cwd, &config);
            if workspace
                .source_path(&joined)
                .is_ok_and(|path| path.is_dir())
            {
                PHPUNIT_CONFIGS
                    .iter()
                    .map(|name| join_rel(&config, name))
                    .find(|file| {
                        workspace
                            .source_path(&join_rel(cwd, file))
                            .is_ok_and(|path| path.is_file())
                    })
                    .unwrap_or(config)
            } else {
                config
            }
        });
        phpunit_facts(workspace, config.as_deref(), &mut runner);
    }
    runner
}

const MIX_OPTIONS: Options = Options {
    plain: &[
        "--color",
        "--no-color",
        "--cover",
        "--force",
        "--no-archives-check",
        "--no-compile",
        "--no-deps-check",
        "--no-elixir-version-check",
        "--preload-modules",
        "--raise",
        "--trace",
        "--warnings-as-errors",
        "--all-warnings",
    ],
    values: &[
        "--seed",
        "--timeout",
        "--max-cases",
        "--max-failures",
        "--max-requires",
        "--slowest",
        "--slowest-modules",
        "--export-coverage",
        "--repeat-until-failure",
        "--exit-status",
        "--profile-require",
    ],
    select_values: &[
        "--only",
        "--exclude",
        "--include",
        "--partitions",
        "--name-pattern",
    ],
    unknown: &[
        "--listen-on-stdin",
        "--dry-run",
        "--breakpoints",
        "--formatter",
        "--help",
    ],
};

/// `mix test`: a path on the command line selects.
fn mix_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let scan = strict_scan(tail, &MIX_OPTIONS, &|_| None);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("mix test {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| scan.positional.first().map(|path| (*path).to_owned()));
    let mut runner = Runner::with_selects(Kind::Mix, cwd, base, selects);
    if runner.selects.is_none() {
        mix_facts(workspace, &mut runner);
    }
    runner
}

const SWIFT_OPTIONS: Options = Options {
    plain: &[
        "--skip-build",
        "-v",
        "--verbose",
        "--very-verbose",
        "-vv",
        "-q",
        "--quiet",
        "--parallel",
        "--no-parallel",
        "--enable-code-coverage",
        "--disable-code-coverage",
        "--enable-testable-imports",
        "--disable-testable-imports",
        "--enable-xctest",
        "--disable-xctest",
        "--enable-swift-testing",
        "--disable-swift-testing",
        "--disable-sandbox",
        "--disable-automatic-resolution",
        "--only-use-versions-from-resolved-file",
        "--force-resolved-versions",
        "--skip-update",
        "--disable-dependency-cache",
        "--enable-dependency-cache",
        "--disable-package-manifest-caching",
        "--enable-index-store",
        "--disable-index-store",
        "--static-swift-stdlib",
        "--no-static-swift-stdlib",
    ],
    values: &[
        "-c",
        "--configuration",
        "--build-path",
        "--scratch-path",
        "-j",
        "--jobs",
        "--num-workers",
        "--xunit-output",
        "--sanitize",
        "-Xswiftc",
        "-Xcc",
        "-Xlinker",
        "-Xcxx",
        "--triple",
        "--sdk",
        "--toolchain",
        "--swift-sdk",
        "--swift-sdks-path",
        "--cache-path",
        "--config-path",
        "--security-path",
        "--manifest-cache",
        "--pkg-config-path",
        "--attachments-path",
    ],
    select_values: &["--filter", "--skip", "--test-product", "--package-path"],
    unknown: &[
        "-l",
        "--list-tests",
        "--show-codecov-path",
        "--show-code-coverage-path",
        "-h",
        "--help",
        "--version",
    ],
};

/// `swift test`.
fn swift_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let scan = strict_scan(tail, &SWIFT_OPTIONS, &|_| None);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("swift test {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| scan.positional.first().map(|word| (*word).to_owned()));
    let mut runner = Runner::with_selects(Kind::Swift, cwd, base, selects);
    if runner.selects.is_none() {
        swift_facts(workspace, &mut runner);
    }
    runner
}

const SBT_OPTIONS: Options = Options {
    plain: &[
        "-batch",
        "--batch",
        "-no-colors",
        "--no-colors",
        "-color=never",
        "--color=never",
        "-color=always",
        "--color=always",
        "-color=auto",
        "--color=auto",
        "-error",
        "--error",
        "-warn",
        "--warn",
        "-info",
        "--info",
        "-debug",
        "--debug",
        "-v",
        "--verbose",
        "-d",
        "-timings",
        "--timings",
        "-traces",
        "--traces",
        "-no-share",
        "--no-share",
        "-no-global",
        "--no-global",
        "-client",
        "--client",
        "--supershell=false",
        "--supershell=never",
        "--supershell=true",
        "--supershell=auto",
    ],
    values: &[
        "-mem",
        "--mem",
        "-sbt-version",
        "--sbt-version",
        "-sbt-dir",
        "--sbt-dir",
        "-sbt-boot",
        "--sbt-boot",
        "-sbt-cache",
        "--sbt-cache",
        "-ivy",
        "--ivy",
        "-java-home",
        "--java-home",
        "-jvm-opts",
        "--jvm-opts",
        "-sbt-opts",
        "--sbt-opts",
        "-color",
        "--color",
        "--supershell",
    ],
    select_values: &["--sbt-script", "-sbt-jar"],
    unknown: &[
        "-h",
        "--help",
        "-V",
        "--version",
        "--numeric-version",
        "--script-version",
        "-sbt-create",
        "--sbt-create",
        "-jvm-debug",
        "--jvm-debug",
    ],
};

fn sbt_special_arg(word: &str) -> Option<Word> {
    if word.starts_with("-J") && word.len() > 2 {
        return Some(Word::Plain);
    }
    if let Some(prop) = word.strip_prefix("-D") {
        if prop.is_empty() {
            return Some(Word::Selects);
        }
        return Some(if prop.starts_with("test.") {
            Word::Selects
        } else {
            Word::Plain
        });
    }
    None
}

/// Index of the positional `test` task in an `sbt` command's `argv`, skipping
/// option values (such as `-mem 2048` or `--sbt-dir test`).
pub fn sbt_test_task_index(argv: &[String]) -> Option<usize> {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let unwrapped = justless_shell::filters::unwrap_tool(&words);
    let start = words.len().saturating_sub(unwrapped.len()) + 1;
    let mut index = start;
    while index < words.len() {
        let word = words[index];
        if word == "--" {
            break;
        }
        let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
        let inline = word.contains('=');
        if SBT_OPTIONS.values.contains(&flag) || SBT_OPTIONS.select_values.contains(&flag) {
            index += if inline { 1 } else { 2 };
            continue;
        }
        if word.trim() == "test" {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// `sbt [options] [clean] test`.
fn sbt_command(
    workspace: &Workspace,
    index: &Index,
    cwd: &str,
    base: Vec<String>,
    tail: &[&str],
) -> Runner {
    let scan = strict_scan(tail, &SBT_OPTIONS, &sbt_special_arg);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("sbt {mode}"));
    }
    let tasks = scan.positional;
    if tasks.is_empty() {
        return Runner::unknown(cwd, base, "sbt interactive shell");
    }
    for task in &tasks {
        let trimmed = task.trim();
        if trimmed.starts_with('~') {
            return Runner::unknown(cwd, base, format!("sbt watch mode ({trimmed})"));
        }
    }
    let mut selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, SBT_OPTIONS.values));
    if selects.is_none() {
        for task in &tasks {
            let trimmed = task.trim();
            if trimmed.starts_with("testOnly")
                || trimmed.starts_with("testQuick")
                || trimmed.contains("/test")
                || trimmed.contains("/ test")
                || trimmed.contains(":test")
            {
                selects = Some(trimmed.to_owned());
                break;
            }
        }
    }
    if selects.is_none() {
        let test_count = tasks.iter().filter(|t| t.trim() == "test").count();
        let all_supported = tasks.iter().all(|t| matches!(t.trim(), "clean" | "test"));
        if test_count != 1 || !all_supported {
            return Runner::unknown(cwd, base, format!("sbt {}", tasks.join(" ")));
        }
    }
    let mut runner = Runner::with_selects(Kind::Sbt, cwd, base, selects);
    if runner.selects.is_none() {
        sbt_facts(workspace, index, &mut runner);
    }
    runner
}

const CTEST_OPTIONS: Options = Options {
    plain: &[
        "--output-on-failure",
        "--stop-on-failure",
        "-V",
        "--verbose",
        "-VV",
        "--extra-verbose",
        "--debug",
        "--progress",
        "--no-compress-output",
        "--force-new-ctest-process",
        "--schedule-random",
    ],
    values: &[
        "--test-dir",
        "-j",
        "--parallel",
        "-C",
        "--build-config",
        "--timeout",
        "--stop-time",
        "--test-load",
        "-O",
        "--output-log",
        "--output-junit",
        "--test-output-size-passed",
        "--test-output-size-failed",
        "--test-output-truncation",
        "--repeat",
        "--repeat-until-fail",
        "--resource-spec-file",
        "--max-width",
        "--no-tests",
    ],
    select_values: &[
        "-R",
        "--tests-regex",
        "-E",
        "--exclude-regex",
        "-L",
        "--label-regex",
        "-LE",
        "--label-exclude",
        "-I",
        "--tests-information",
        "-FA",
        "--fixture-exclude-any",
        "-FS",
        "--fixture-exclude-setup",
        "-FC",
        "--fixture-exclude-cleanup",
        "--preset",
        "--tests-from-file",
        "--exclude-from-file",
        "--test-action",
        "-T",
        "--dashboard",
        "-M",
        "--test-model",
        "-S",
        "--script",
        "-SP",
        "--script-new-process",
        "-D",
    ],
    unknown: &[
        "-N",
        "--show-only",
        "-Q",
        "--quiet",
        "-h",
        "-H",
        "--help",
        "--help-full",
        "--help-man",
        "--version",
        "--list-presets",
        "--print-labels",
        "--build-and-test",
        "--interactive-debug-mode",
    ],
};

fn ctest_special_arg(word: &str) -> Option<Word> {
    if matches!(word, "--rerun-failed" | "-U" | "--union") {
        return Some(Word::Selects);
    }
    if word.starts_with("--no-tests=") {
        return Some(Word::Plain);
    }
    if word.len() > 2
        && word.starts_with('-')
        && !word.starts_with("--")
        && word.is_char_boundary(2)
        && word.as_bytes()[1].is_ascii()
    {
        let rest = &word[2..];
        match &word[..2] {
            "-j" if rest.bytes().all(|b| b.is_ascii_digit()) => return Some(Word::Plain),
            "-C" | "-O" => return Some(Word::Plain),
            "-R" | "-E" | "-L" | "-I" | "-T" | "-M" | "-S" | "-D" | "-F" => {
                return Some(Word::Selects);
            }
            "-N" | "-Q" => return Some(Word::Unknown),
            _ => {}
        }
    }
    None
}

/// Finds the nearest CMake project root (`CMakeLists.txt`) at or above `cwd`.
fn cmake_workspace_root(workspace: &Workspace, index: &Index, cwd: &str) -> String {
    let mut dir = cwd.to_owned();
    loop {
        let rel = join_rel(&dir, "CMakeLists.txt");
        if index.files.contains_key(&rel) || workspace.root.join(&rel).is_file() {
            return dir;
        }
        if dir.is_empty() {
            break;
        }
        dir = parent(&dir).to_owned();
    }
    cwd.to_owned()
}

/// `ctest [options]`.
fn ctest_command(
    workspace: &Workspace,
    index: &Index,
    cwd: &str,
    base: Vec<String>,
    tail: &[&str],
) -> Runner {
    let scan = strict_scan(tail, &CTEST_OPTIONS, &ctest_special_arg);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("ctest {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, CTEST_OPTIONS.values))
        .or_else(|| scan.positional.first().map(|word| (*word).to_owned()));
    let root = cmake_workspace_root(workspace, index, cwd);
    let test_dir = flag_value(tail, "--test-dir");
    let mut runner = Runner::with_selects(Kind::Ctest, &root, base.clone(), selects);
    if runner.selects.is_none() {
        runner.ctest = Some(CtestConfig {
            prefix: base,
            test_dir,
        });
    }
    runner
}

/// Whether `file` matches Bun's default test file discovery conventions.
pub fn is_bun_test_file(file: &str) -> bool {
    js_test_stem(file).is_some_and(|stem| {
        stem.ends_with(".test")
            || stem.ends_with(".spec")
            || stem.ends_with("_test")
            || stem.ends_with("_spec")
    })
}

/// Whether `file` matches Node's `node --test` default discovery conventions.
pub fn is_node_test_file(file: &str) -> bool {
    let Some(stem) = js_test_stem(file) else {
        return false;
    };
    let in_test_dir = Path::new(file)
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|part| part.as_os_str().to_str() == Some("test"));
    in_test_dir
        || stem == "test"
        || stem.starts_with("test-")
        || stem.ends_with(".test")
        || stem.ends_with("-test")
        || stem.ends_with("_test")
}

/// Whether `file` matches Playwright's / Vitest's default `*.test.*` or `*.spec.*` pattern.
pub fn is_dot_test_or_spec_file(file: &str) -> bool {
    js_test_stem(file).is_some_and(|stem| stem.ends_with(".test") || stem.ends_with(".spec"))
}

/// Whether `file` is a Dart/Flutter test file under `<root>/test/` (`*_test.dart`).
pub fn is_dart_test_file(root: &str, file: &str) -> bool {
    under(file, root) && file.ends_with("_test.dart") && rel_to(file, root).starts_with("test/")
}

/// Whether `file` is a Ruby Minitest / Rails test file under `<root>/test/`
/// (`*_test.rb`), excluding support/fixture/factory directories.
pub fn is_minitest_file(root: &str, file: &str) -> bool {
    if !under(file, root) {
        return false;
    }
    let rel = rel_to(file, root);
    rel.starts_with("test/")
        && rel.ends_with("_test.rb")
        && !rel.starts_with("test/support/")
        && !rel.starts_with("test/fixtures/")
        && !rel.starts_with("test/factories/")
}

/// Copies a JSON string literal starting at `bytes[*i] == b'"'` verbatim into `out`.
fn copy_json_string(src: &str, bytes: &[u8], i: &mut usize, out: &mut String) {
    out.push('"');
    *i += 1;
    while *i < bytes.len() {
        let b = bytes[*i];
        let ch = src[*i..].chars().next().unwrap();
        out.push(ch);
        if b == b'\\' && *i + 1 < bytes.len() {
            let next = src[*i + 1..].chars().next().unwrap();
            out.push(next);
            *i += 1 + next.len_utf8();
            continue;
        }
        *i += ch.len_utf8();
        if b == b'"' {
            break;
        }
    }
}

/// Strips JSONC `//` / `/* */` comments and trailing commas outside string
/// literals so `serde_json` can parse `.jsonc` files (`deno.jsonc`, `.mocharc.jsonc`).
pub(crate) fn strip_jsonc(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut no_comments = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => copy_json_string(text, bytes, &mut i, &mut no_comments),
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            _ => {
                let ch = text[i..].chars().next().unwrap();
                no_comments.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    let nb = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    while j < nb.len() {
        match nb[j] {
            b'"' => copy_json_string(&no_comments, nb, &mut j, &mut out),
            b',' => {
                let mut k = j + 1;
                while k < nb.len() && nb[k].is_ascii_whitespace() {
                    k += 1;
                }
                if !matches!(nb.get(k), Some(b'}' | b']')) {
                    out.push(',');
                }
                j += 1;
            }
            _ => {
                let ch = no_comments[j..].chars().next().unwrap();
                out.push(ch);
                j += ch.len_utf8();
            }
        }
    }
    out
}

/// Segment-aware path glob matcher: `*` and `?` stay inside one path segment,
/// and `**` matches zero or more whole segments.
pub fn glob_match_path(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut dp = vec![vec![false; segs.len() + 1]; pat.len() + 1];
    dp[0][0] = true;
    for i in 1..=pat.len() {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=segs.len() {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=segs.len() {
                if dp[i - 1][j - 1] && wildcard(pat[i - 1], segs[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[pat.len()][segs.len()]
}

/// Expands simple single-level `{a,b,c}` braces in a Mocha spec pattern,
/// rejecting negations, absolute paths, `..`, character classes, or extglobs.
fn expand_mocha_spec(raw: &str) -> Result<Vec<String>, ()> {
    let clean = raw.trim().trim_start_matches("./").trim_end_matches('/');
    if clean.is_empty()
        || clean.starts_with(['!', '/'])
        || clean.contains(['[', ']', '(', ')'])
        || clean.split('/').any(|seg| seg == "..")
    {
        return Err(());
    }
    let mut queue = vec![clean.to_owned()];
    let mut out = Vec::new();
    while let Some(item) = queue.pop() {
        if let Some(open) = item.find('{') {
            let rest = &item[open + 1..];
            let Some(rel_close) = rest.find('}') else {
                return Err(());
            };
            let inner = &rest[..rel_close];
            if inner.contains('{') || inner.is_empty() {
                return Err(());
            }
            let prefix = &item[..open];
            let suffix = &rest[rel_close + 1..];
            let parts: Vec<&str> = inner.split(',').collect();
            if parts.len() + queue.len() + out.len() > 16 {
                return Err(());
            }
            for part in parts {
                queue.push(format!("{prefix}{part}{suffix}"));
            }
        } else if item.contains('}') {
            return Err(());
        } else {
            out.push(item);
        }
    }
    out.reverse();
    Ok(out)
}

fn is_mocha_code_file(file: &str) -> bool {
    matches!(
        Path::new(file).extension().and_then(|e| e.to_str()),
        Some("js" | "cjs" | "mjs" | "ts" | "cts" | "mts" | "jsx" | "tsx")
    )
}

fn mocha_test_tree_tail(rel: &str) -> Option<&str> {
    for dir in ["test/", "tests/", "spec/"] {
        if let Some(rest) = rel.strip_prefix(dir) {
            return Some(rest);
        }
        let mid = format!("/{dir}");
        if let Some((_, rest)) = rel.split_once(&mid) {
            return Some(rest);
        }
    }
    None
}

fn has_mocha_helper_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "helper",
        "setup",
        "fixture",
        "support",
        "hooks",
        "bootstrap",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Whether `rel` (relative to the Mocha runner root) names a helper/setup/fixture
/// path under `test/`/`tests/`/`spec/`.
fn is_mocha_helper_path(rel: &str) -> bool {
    let Some(tail) = mocha_test_tree_tail(rel) else {
        return false;
    };
    tail.split('/').any(has_mocha_helper_keyword)
}

/// Whether a changed file under a Mocha runner root is a test helper, setup,
/// fixture, or non-test support file under `test/`/`tests/`/`spec/` that must
/// trigger a conservative full-suite fallback.
pub fn is_mocha_helper_or_setup(root: &str, file: &str) -> bool {
    if !under(file, root) {
        return false;
    }
    let rel = rel_to(file, root);
    if mocha_test_tree_tail(rel).is_none() {
        return false;
    }
    is_mocha_helper_path(rel) || !is_dot_test_or_spec_file(file)
}

/// Normalizes a relative path without filesystem access, returning `None` if it
/// climbs above the workspace root or is absolute.
fn normalize_rel(path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Whether `file` matches a `--require` / `.mocharc` `require` or `file` entry.
pub fn mocha_requires_file(runner: &Runner, file: &str) -> bool {
    const EXTS: &[&str] = &["js", "cjs", "mjs", "ts", "cts", "mts", "jsx", "tsx"];
    for req in &runner.mocha.requires {
        let trimmed = req.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') {
            continue;
        }
        let joined = join_rel(&runner.root, trimmed.trim_start_matches("./"));
        let Some(norm) = normalize_rel(&joined) else {
            continue;
        };
        if norm.is_empty() {
            continue;
        }
        if file == norm {
            return true;
        }
        for ext in EXTS {
            if file == format!("{norm}.{ext}") || file == format!("{norm}/index.{ext}") {
                return true;
            }
        }
    }
    false
}

/// Whether Mocha's CLI `argv` includes an array-valued option (like `-r`/`--require`
/// or `--extension`) where trailing positional test files must be separated by `--`
/// so yargs never swallows them into the option.
pub fn has_mocha_array_opt(argv: &[String]) -> bool {
    argv.iter().any(|word| {
        let flag = word.split_once('=').map_or(word.as_str(), |(f, _)| f);
        matches!(
            flag,
            "-r" | "--require"
                | "--extension"
                | "--globals"
                | "--global"
                | "-O"
                | "--reporter-option"
                | "--reporter-options"
                | "-n"
                | "--node-option"
        )
    })
}

/// Whether Mocha's full suite collects `file`, respecting `.mocharc.*`,
/// `--extension`, and `--recursive` defaults conservatively.
pub fn mocha_collects(index: &Index, runner: &Runner, file: &str) -> bool {
    if !runner.contains(file) || !is_mocha_code_file(file) {
        return false;
    }
    let rel = runner.relative(file);
    if is_mocha_helper_path(rel) {
        return false;
    }
    if !is_dot_test_or_spec_file(file) && !holds_indexed_test(index, file) {
        return false;
    }
    let ext = Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let default_exts = ["js", "cjs", "mjs"];
    let ext_allowed = if runner.mocha.extensions.is_empty() {
        default_exts.contains(&ext)
    } else {
        runner.mocha.extensions.iter().any(|allowed| allowed == ext)
    };
    let matches_dir = |dir: &str| {
        let prefix = format!("{dir}/");
        let Some(rest) = rel.strip_prefix(&prefix) else {
            return false;
        };
        ext_allowed && (runner.mocha.recursive || !rest.contains('/'))
    };
    if runner.mocha.specs.is_empty() {
        return matches_dir("test");
    }
    for spec in &runner.mocha.specs {
        let Ok(expanded) = expand_mocha_spec(spec) else {
            return false;
        };
        for pat in expanded {
            let is_glob = pat.contains(['*', '?']);
            let last = pat.rsplit('/').next().unwrap_or(&pat);
            let is_dir = !is_glob && !last.contains('.');
            if (is_dir && matches_dir(&pat)) || (!is_dir && glob_match_path(&pat, rel)) {
                return true;
            }
        }
    }
    false
}

const MOCHA_OPTIONS: Options = Options {
    plain: &[
        "--color",
        "-c",
        "--colors",
        "--no-color",
        "--no-colors",
        "--bail",
        "-b",
        "--no-bail",
        "--parallel",
        "-p",
        "--no-parallel",
        "--exit",
        "--no-exit",
        "--forbid-only",
        "--forbid-pending",
        "--check-leaks",
        "--recursive",
        "--sort",
        "--full-trace",
        "--diff",
        "--no-diff",
        "--inline-diffs",
        "--allow-uncaught",
        "--async-only",
        "-A",
        "--delay",
        "--fail-zero",
        "--no-fail-zero",
        "--growl",
        "-G",
        "--no-timeouts",
        "--enable-source-maps",
        "--trace-warnings",
        "--no-config",
        "--no-package",
    ],
    values: &[
        "--reporter",
        "-R",
        "--reporter-option",
        "--reporter-options",
        "-O",
        "--timeout",
        "-t",
        "--timeouts",
        "--require",
        "-r",
        "--extension",
        "--jobs",
        "-j",
        "--retries",
        "--ui",
        "-u",
        "--slow",
        "-s",
        "--globals",
        "--global",
        "--node-option",
        "-n",
    ],
    // Filtering, explicit spec/file/exclude, or custom config path keep the
    // command as given. `--invert`/`-i` is unlisted so `strict_scan` also marks
    // it `Word::Selects`.
    select_values: &[
        "--grep",
        "-g",
        "--fgrep",
        "-f",
        "--spec",
        "--file",
        "--exclude",
        "--config",
        "--package",
    ],
    unknown: &[
        "--watch",
        "-w",
        "--watch-files",
        "--watch-ignore",
        "--help",
        "-h",
        "--version",
        "-V",
        "--dry-run",
        "--list-interfaces",
        "--list-reporters",
    ],
};

fn missing_value_flag(tail: &[&str], value_flags: &[&str]) -> Option<String> {
    let mut words = tail.iter();
    while let Some(&word) = words.next() {
        if word == "--" {
            break;
        }
        if !word.contains('=') && value_flags.contains(&word) && words.next().is_none() {
            return Some(word.to_owned());
        }
    }
    None
}

fn push_mocha_extensions(target: &mut Vec<String>, raw: &str) {
    for part in raw.split(',') {
        let ext = part.trim().trim_start_matches('.');
        if !ext.is_empty() && !target.iter().any(|existing| existing == ext) {
            target.push(ext.to_owned());
        }
    }
}

/// Scans Mocha CLI flags without reading workspace files (reusable in both
/// `classify` and `resolve_script`).
fn mocha_scan_runner(cwd: &str, base: Vec<String>, tail: &[&str]) -> Result<Runner, String> {
    let scan = strict_scan(tail, &MOCHA_OPTIONS, &|word| {
        if word.starts_with('-') && !word.starts_with("--") && word.len() > 2 && !word.contains('=')
        {
            // Bundled short flags like `-bw` (watch) or `-bh` (help).
            let bytes = &word.as_bytes()[1..];
            for &b in bytes {
                if matches!(b, b'w' | b'h' | b'V') {
                    return Some(Word::Unknown);
                }
                if matches!(b, b'g' | b'f' | b'i') {
                    return Some(Word::Selects);
                }
                if matches!(b, b'R' | b'O' | b't' | b'r' | b'j' | b'u' | b's' | b'n') {
                    return Some(Word::Selects);
                }
            }
            return Some(Word::Selects);
        }
        None
    });
    if let Some(mode) = scan.unknown {
        return Err(format!("mocha {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, MOCHA_OPTIONS.values))
        .or_else(|| scan.positional.first().map(|word| (*word).to_owned()));
    let mut runner = Runner::with_selects(Kind::Mocha, cwd, base, selects);
    if runner.selects.is_none() {
        let mut words = tail.iter();
        while let Some(&word) = words.next() {
            if word == "--" {
                break;
            }
            match word {
                "--recursive" => runner.mocha.recursive = true,
                "--no-config" => runner.mocha.no_config = true,
                "--no-package" => runner.mocha.no_package = true,
                "-r" | "--require" => {
                    if let Some(&val) = words.next() {
                        runner.mocha.requires.push(val.to_owned());
                    }
                }
                "--extension" => {
                    if let Some(&val) = words.next() {
                        runner.mocha.cli_extensions = true;
                        push_mocha_extensions(&mut runner.mocha.extensions, val);
                    }
                }
                other => {
                    if let Some(val) = other.strip_prefix("--require=") {
                        runner.mocha.requires.push(val.to_owned());
                    } else if let Some(val) = other.strip_prefix("--extension=") {
                        runner.mocha.cli_extensions = true;
                        push_mocha_extensions(&mut runner.mocha.extensions, val);
                    } else if !other.contains('=') && MOCHA_OPTIONS.values.contains(&other) {
                        words.next();
                    }
                }
            }
        }
    }
    Ok(runner)
}

fn mocha_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    match mocha_scan_runner(cwd, base.clone(), tail) {
        Ok(mut runner) => {
            if runner.selects.is_none() {
                mocha_facts(workspace, &mut runner);
            }
            runner
        }
        Err(reason) => Runner::unknown(cwd, base, reason),
    }
}

/// Applies a parsed JSON Mocha configuration object (`.mocharc.json`,
/// `.mocharc.jsonc`, or `package.json["mocha"]`) onto `runner`.
fn apply_mocha_json_config(rel: &str, obj: &serde_json::Map<String, Value>, runner: &mut Runner) {
    const SENSITIVE: &[&str] = &[
        "exclude",
        "ignore",
        "grep",
        "fgrep",
        "invert",
        "watch",
        "watch-files",
        "watch-ignore",
        "watchFiles",
        "watchIgnore",
    ];
    for key in SENSITIVE {
        if let Some(val) = obj.get(*key) {
            let active = match val {
                Value::Bool(b) => *b,
                Value::Null => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                _ => true,
            };
            if active {
                runner.discovery.custom = Some(format!(
                    "{rel} configures Mocha `{key}` filtering/watch rules"
                ));
                return;
            }
        }
    }
    let read_strings = |key: &str| -> Result<Vec<String>, ()> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(s)) => Ok(vec![s.clone()]),
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or(()))
                .collect(),
            _ => Err(()),
        }
    };
    if let Ok(reqs) = read_strings("require") {
        runner.mocha.requires.extend(reqs);
    } else {
        runner.discovery.custom = Some(format!("{rel} has non-string Mocha `require` settings"));
        return;
    }
    if let Ok(files) = read_strings("file") {
        runner.mocha.requires.extend(files);
    } else {
        runner.discovery.custom = Some(format!("{rel} has non-string Mocha `file` settings"));
        return;
    }
    if !runner.mocha.cli_extensions {
        if let Ok(exts) = read_strings("extension") {
            for ext in exts {
                push_mocha_extensions(&mut runner.mocha.extensions, &ext);
            }
        } else {
            runner.discovery.custom =
                Some(format!("{rel} has non-string Mocha `extension` settings"));
            return;
        }
    }
    if obj.get("recursive").and_then(Value::as_bool) == Some(true) {
        runner.mocha.recursive = true;
    }
    if let Ok(specs) = read_strings("spec") {
        for spec in &specs {
            if expand_mocha_spec(spec).is_err() {
                runner.discovery.custom = Some(format!(
                    "{rel} uses a Mocha `spec` pattern ({spec}) Justless cannot narrow safely"
                ));
                return;
            }
        }
        runner.mocha.specs = specs;
    } else {
        runner.discovery.custom = Some(format!("{rel} has non-string Mocha `spec` settings"));
    }
}

/// Applies simple top-level YAML Mocha configuration (`.mocharc.yml`/`.yaml`)
/// onto `runner`, falling back conservatively on complex or filtering keys.
fn apply_mocha_yaml_config(rel: &str, text: &str, runner: &mut Runner) {
    let mut map = BTreeMap::<String, Vec<String>>::new();
    let mut current_key: Option<String> = None;
    for raw in text.lines() {
        let stripped = strip_yaml_comment(raw);
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
            continue;
        }
        if raw.starts_with([' ', '\t']) {
            let Some(key) = &current_key else {
                continue;
            };
            if let Some(item) = trimmed.strip_prefix('-') {
                let val = unquote_yaml_scalar(item.trim());
                if !val.is_empty() {
                    map.entry(key.clone()).or_default().push(val);
                }
            } else if matches!(
                key.as_str(),
                "spec" | "require" | "file" | "extension" | "exclude" | "ignore"
            ) {
                runner.discovery.custom =
                    Some(format!("{rel} uses complex YAML syntax under `{key}`"));
                return;
            }
            continue;
        }
        let Some((k, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim().to_owned();
        let val = rest.trim();
        if val.starts_with(['|', '>', '&', '*']) {
            runner.discovery.custom = Some(format!("{rel} uses complex YAML syntax under `{key}`"));
            return;
        }
        current_key = Some(key.clone());
        if val.is_empty() {
            map.entry(key).or_default();
        } else if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let items: Vec<String> = inner
                .split(',')
                .map(|part| unquote_yaml_scalar(part.trim()))
                .filter(|s| !s.is_empty())
                .collect();
            map.entry(key).or_default().extend(items);
        } else {
            map.entry(key).or_default().push(unquote_yaml_scalar(val));
        }
    }
    for sensitive in [
        "exclude",
        "ignore",
        "grep",
        "fgrep",
        "invert",
        "watch",
        "watch-files",
        "watch-ignore",
        "watchFiles",
        "watchIgnore",
    ] {
        if let Some(vals) = map.get(sensitive)
            && vals
                .iter()
                .any(|v| !v.is_empty() && v != "false" && v != "null" && v != "~")
        {
            runner.discovery.custom = Some(format!(
                "{rel} configures Mocha `{sensitive}` filtering/watch rules"
            ));
            return;
        }
    }
    if let Some(reqs) = map.get("require") {
        runner.mocha.requires.extend(reqs.iter().cloned());
    }
    if let Some(files) = map.get("file") {
        runner.mocha.requires.extend(files.iter().cloned());
    }
    if !runner.mocha.cli_extensions
        && let Some(exts) = map.get("extension")
    {
        for ext in exts {
            push_mocha_extensions(&mut runner.mocha.extensions, ext);
        }
    }
    if map
        .get("recursive")
        .is_some_and(|vals| vals.iter().any(|v| v == "true"))
    {
        runner.mocha.recursive = true;
    }
    if let Some(specs) = map.get("spec") {
        for spec in specs {
            if expand_mocha_spec(spec).is_err() {
                runner.discovery.custom = Some(format!(
                    "{rel} uses a Mocha `spec` pattern ({spec}) Justless cannot narrow safely"
                ));
                return;
            }
        }
        runner.mocha.specs = specs.clone();
    }
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(b'"'), b'\\') => i += 1,
            (Some(q), b) if b == q => quote = None,
            (None, b'"' | b'\'') => quote = Some(bytes[i]),
            (None, b'#') if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn unquote_yaml_scalar(s: &str) -> String {
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|rest| rest.strip_suffix(q)) {
            return inner.to_owned();
        }
    }
    s.to_owned()
}

/// Reads `.mocharc.*` and `package.json["mocha"]` under `runner.root`.
fn mocha_facts(workspace: &Workspace, runner: &mut Runner) {
    if !runner.mocha.no_config {
        for js_cfg in [".mocharc.js", ".mocharc.cjs", ".mocharc.mjs"] {
            let rel = join_rel(&runner.root, js_cfg);
            match read_config(workspace, &rel) {
                Ok(Some(_)) => {
                    runner.discovery.custom = Some(format!(
                        "{rel} is a JavaScript Mocha config whose test rules cannot be verified statically"
                    ));
                    return;
                }
                Ok(None) => {}
                Err(why) => {
                    runner.unreadable = Some(why);
                    return;
                }
            }
        }
        for yaml_cfg in [".mocharc.yaml", ".mocharc.yml"] {
            let rel = join_rel(&runner.root, yaml_cfg);
            match read_config(workspace, &rel) {
                Ok(Some(text)) => {
                    apply_mocha_yaml_config(&rel, &text, runner);
                    return;
                }
                Ok(None) => {}
                Err(why) => {
                    runner.unreadable = Some(why);
                    return;
                }
            }
        }
        for json_cfg in [".mocharc.jsonc", ".mocharc.json"] {
            let rel = join_rel(&runner.root, json_cfg);
            match read_config(workspace, &rel) {
                Ok(Some(text)) => {
                    let cleaned = strip_jsonc(&text);
                    match serde_json::from_str::<Value>(&cleaned) {
                        Ok(Value::Object(obj)) => apply_mocha_json_config(&rel, &obj, runner),
                        _ => {
                            runner.discovery.custom =
                                Some(format!("{rel} could not be parsed as a Mocha JSON object"));
                        }
                    }
                    return;
                }
                Ok(None) => {}
                Err(why) => {
                    runner.unreadable = Some(why);
                    return;
                }
            }
        }
    }
    if !runner.mocha.no_package {
        let pkg_rel = join_rel(&runner.root, "package.json");
        match read_config(workspace, &pkg_rel) {
            Ok(Some(text)) => {
                if let Ok(json) = serde_json::from_str::<Value>(&text)
                    && let Some(mocha) = json.get("mocha")
                    && !mocha.is_null()
                {
                    match mocha.as_object() {
                        Some(obj) => apply_mocha_json_config(&pkg_rel, obj, runner),
                        None => {
                            runner.discovery.custom =
                                Some(format!("{pkg_rel} has a non-object `mocha` configuration"));
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(why) => {
                runner.unreadable = Some(why);
            }
        }
    }
}

const MINITEST_OPTIONS: Options = Options {
    plain: &[
        "-v",
        "--verbose",
        "-f",
        "--fail-fast",
        "-b",
        "--backtrace",
        "-d",
        "--defer-output",
        "-c",
        "--color",
        "--no-color",
        "--pride",
        "-w",
        "--warnings",
        "--no-plugins",
    ],
    values: &["-s", "--seed"],
    select_values: &["-n", "--name", "-e", "--exclude", "-l", "--line"],
    unknown: &["-h", "--help", "--version"],
};

/// `rails test`, `bin/rails test`, `bundle exec rails test`, etc.
fn minitest_command(cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let scan = strict_scan(tail, &MINITEST_OPTIONS, &|_| None);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("rails test {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, MINITEST_OPTIONS.values))
        .or_else(|| scan.positional.first().map(|word| (*word).to_owned()));
    Runner::with_selects(Kind::Minitest, cwd, base, selects)
}

const RAKE_OPTIONS: Options = Options {
    plain: &[
        "-q",
        "--quiet",
        "-s",
        "--silent",
        "-v",
        "--verbose",
        "-t",
        "--trace",
        "--backtrace",
        "-m",
        "--multitask",
    ],
    values: &["-j", "--jobs"],
    select_values: &["-f", "--rakefile", "-C", "--directory"],
    unknown: &[
        "-h",
        "-H",
        "--help",
        "-V",
        "--version",
        "-T",
        "--tasks",
        "-D",
        "--describe",
        "-P",
        "--prereqs",
        "-n",
        "--dry-run",
    ],
};

/// `rake test` / `bundle exec rake test`: recognized only when Minitest tests
/// exist under `test/**/*_test.rb` and `Rakefile` is not an RSpec task; subset
/// runs via `TEST=<single_file>` (never rewritten to `ruby`) and falls back on >1.
fn rake_test_command(
    workspace: &Workspace,
    index: &Index,
    cwd: &str,
    base: Vec<String>,
    tail: &[&str],
) -> Runner {
    let rakefile = join_rel(cwd, "Rakefile");
    if contains(workspace, &rakefile, "RSpec::Core::RakeTask") {
        return Runner::unknown(cwd, base, "rake test (RSpec RakeTask)");
    }
    if !index.files.keys().any(|file| is_minitest_file(cwd, file)) {
        return Runner::unknown(cwd, base, "rake test (no test/*_test.rb files)");
    }
    let scan = strict_scan(tail, &RAKE_OPTIONS, &|_| None);
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("rake test {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, RAKE_OPTIONS.values))
        .or_else(|| scan.positional.first().map(|word| (*word).to_owned()));
    let mut runner = Runner::with_selects(Kind::Minitest, cwd, base, selects);
    runner.minitest_rake = true;
    runner
}

const ZIG_TEST_OPTIONS: Options = Options {
    plain: &[
        "-fno-emit-bin",
        "-freference-trace",
        "-fno-reference-trace",
        "-fsingle-threaded",
        "-fno-single-threaded",
        "-fstrip",
        "-fno-strip",
        "-lc",
        "-lc++",
        "-fllvm",
        "-fno-llvm",
        "-flld",
        "-fno-lld",
        "--test-evented-io",
        "--verbose-link",
        "--verbose-cc",
        "--verbose-cimport",
        "--verbose-llvm-ir",
        "--verbose-air",
        "--verbose-mir",
        "--verbose-llvm-bc",
        "--verbose-llvm-cpu-features",
        "--verbose-zcu",
    ],
    values: &[
        "-O",
        "-target",
        "--target",
        "-mcpu",
        "-femit-bin",
        "--cache-dir",
        "--global-cache-dir",
        "--zig-lib-dir",
        "--name",
        "-I",
        "-L",
        "-l",
        "-D",
        "--color",
    ],
    // Existing filter, custom runner, name prefix, or external modules keep the
    // command as given.
    select_values: &[
        "--test-filter",
        "--test-name-prefix",
        "--test-runner",
        "--test-cmd",
        "--test-cmd-bin",
        "--main-pkg-path",
        "-M",
        "--mod",
        "--dep",
        "--deps",
    ],
    unknown: &[
        "-h",
        "--help",
        "--version",
        "--show-builtin",
        "--listen",
        "--test-no-exec",
    ],
};

/// `zig test <file.zig>`.
fn zig_test_command(workspace: &Workspace, cwd: &str, base: Vec<String>, tail: &[&str]) -> Runner {
    let scan = strict_scan(tail, &ZIG_TEST_OPTIONS, &|word| {
        if matches!(
            word,
            "-ODebug" | "-OReleaseSafe" | "-OReleaseFast" | "-OReleaseSmall"
        ) {
            return Some(Word::Plain);
        }
        None
    });
    if let Some(mode) = scan.unknown {
        return Runner::unknown(cwd, base, format!("zig test {mode}"));
    }
    let selects = scan
        .selects
        .or_else(|| missing_value_flag(tail, ZIG_TEST_OPTIONS.values));
    if selects.is_some() {
        return Runner::with_selects(Kind::ZigTest, cwd, base, selects);
    }
    if scan.positional.len() != 1 || !scan.positional[0].ends_with(".zig") {
        return Runner::unknown(cwd, base, "zig test (expected a single .zig file)");
    }
    let pos = scan.positional[0];
    let target_file = if Path::new(pos).is_absolute() {
        Path::new(pos)
            .strip_prefix(&workspace.root)
            .ok()
            .and_then(Path::to_str)
            .and_then(normalize_rel)
    } else {
        normalize_rel(&join_rel(cwd, pos))
    };
    let Some(target_file) = target_file.filter(|f| !f.is_empty()) else {
        return Runner::unknown(cwd, base, "zig test target outside workspace");
    };
    let root = if under(&target_file, cwd) {
        cwd.to_owned()
    } else {
        String::new()
    };
    let mut runner = Runner::new(Kind::ZigTest, root, base);
    runner.zig = Some(ZigConfig {
        target_file: Some(target_file),
        is_build: false,
    });
    runner
}

const BAZEL_SAFE_STARTUP_PLAIN: &[&str] = &[
    "--batch",
    "--nobatch",
    "--nosystem_rc",
    "--nohome_rc",
    "--noworkspace_rc",
    "--ignore_all_rc_files",
    "--client_debug",
    "--noclient_debug",
    "--fatal_event_bus_exceptions",
    "--nofatal_event_bus_exceptions",
    "--watchfs",
    "--nowatchfs",
    "--quiet",
    "--noquiet",
    "--block_for_lock",
    "--noblock_for_lock",
    "--write_command_log",
    "--nowrite_command_log",
    "--host_jvm_debug",
    "--autodetect_server_javabase",
    "--noautodetect_server_javabase",
    "--expand_configs_in_place",
    "--noexpand_configs_in_place",
];

const BAZEL_SAFE_STARTUP_VALUES: &[&str] = &[
    "--output_base",
    "--output_user_root",
    "--max_idle_secs",
    "--connect_timeout_secs",
    "--local_startup_timeout_secs",
    "--host_jvm_args",
    "--server_javabase",
    "--install_base",
    "--failure_detail_out",
];

const BAZEL_TEST_PLAIN: &[&str] = &[
    "--build_tests_only",
    "--nobuild_tests_only",
    "--cache_test_results",
    "--nocache_test_results",
    "--keep_going",
    "--nokeep_going",
    "-k",
    "--test_keep_going",
    "--notest_keep_going",
    "--verbose_failures",
    "--noverbose_failures",
    "--show_timestamps",
    "--noshow_timestamps",
    "--subcommands",
    "--nosubcommands",
    "-s",
    "--sandbox_debug",
    "--nosandbox_debug",
    "--test_verbose_timeout_warnings",
    "--notest_verbose_timeout_warnings",
    "--announce_rc",
    "--noannounce_rc",
    "--stamp",
    "--nostamp",
    "--check_visibility",
    "--nocheck_visibility",
    "--remote_upload_local_results",
    "--noremote_upload_local_results",
    "--remote_download_minimal",
    "--remote_download_toplevel",
    "--enable_bzlmod",
    "--noenable_bzlmod",
    "--enable_workspace",
    "--noenable_workspace",
    "--show_progress",
    "--noshow_progress",
    "--show_loading_progress",
    "--noshow_loading_progress",
    "--nocolor",
    "--nocurses",
];

const BAZEL_TEST_VALUES: &[&str] = &[
    "--test_output",
    "--test_summary",
    "--jobs",
    "-j",
    "--local_test_jobs",
    "--compilation_mode",
    "-c",
    "--color",
    "--curses",
    "--test_timeout",
    "--test_env",
    "--test_arg",
    "--action_env",
    "--repo_env",
    "--copt",
    "--cxxopt",
    "--conlyopt",
    "--linkopt",
    "--host_copt",
    "--host_cxxopt",
    "--define",
    "--features",
    "--flaky_test_attempts",
    "--runs_per_test",
    "--test_sharding_strategy",
    "--test_tmpdir",
    "--disk_cache",
    "--repository_cache",
    "--remote_cache",
    "--remote_executor",
    "--build_event_json_file",
    "--build_event_text_file",
    "--build_event_binary_file",
    "--profile",
    "--ui_event_filters",
    "--lockfile_mode",
    "--javabase",
    "--java_runtime_version",
    "--tool_java_runtime_version",
    "--cpu",
    "--platforms",
    "--extra_toolchains",
    "--extra_execution_platforms",
    "--symlink_prefix",
    "--strategy",
    "--spawn_strategy",
    "--sandbox_base",
    "--strip",
    "--combined_report",
];

const BAZEL_TEST_SELECT_VALUES: &[&str] = &[
    "--test_filter",
    "--test_tag_filters",
    "--test_size_filters",
    "--test_lang_filters",
    "--build_tag_filters",
    "--target_pattern_file",
    "--deleted_packages",
    "--config",
];

const BAZEL_TEST_SELECT_PLAIN: &[&str] = &["--build_manual_tests"];

const BAZEL_TEST_UNKNOWN: &[&str] = &["--watch", "-w", "--help", "-h", "--version", "--nobuild"];

fn bazel_valid_pkg_path(pkg: &str) -> bool {
    !pkg.starts_with('/')
        && !pkg.ends_with('/')
        && !pkg.contains(':')
        && pkg
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Parses a Bazel wildcard target scope pattern relative to `rel_cwd` (the
/// command's directory relative to the Bazel workspace root). Concrete targets,
/// negative exclusions (`-//...`), and external repo targets (`@repo//...`)
/// return `None` so they stay in `Mode::Command`.
fn parse_bazel_wildcard_scope(rel_cwd: &str, pattern: &str) -> Option<BazelScope> {
    if pattern.is_empty() || pattern.starts_with('-') || pattern.starts_with('@') {
        return None;
    }
    if pattern == "//..." {
        return Some(BazelScope::Recursive(String::new()));
    }
    if pattern == "//:all" || pattern == "//:*" {
        return Some(BazelScope::PackageAll(String::new()));
    }
    if let Some(rest) = pattern.strip_prefix("//") {
        if let Some(pkg) = rest.strip_suffix("/...") {
            return (!pkg.is_empty() && bazel_valid_pkg_path(pkg))
                .then(|| BazelScope::Recursive(pkg.to_owned()));
        }
        if let Some((pkg, suffix)) = rest.split_once(':')
            && matches!(suffix, "all" | "*")
            && !pkg.is_empty()
            && bazel_valid_pkg_path(pkg)
        {
            return Some(BazelScope::PackageAll(pkg.to_owned()));
        }
        return None;
    }
    if pattern == ":all" || pattern == ":*" {
        return Some(BazelScope::PackageAll(rel_cwd.to_owned()));
    }
    if pattern == "..." || pattern == "./..." {
        return Some(BazelScope::Recursive(rel_cwd.to_owned()));
    }
    let rel = pattern.strip_prefix("./").unwrap_or(pattern);
    if let Some(pkg) = rel.strip_suffix("/...") {
        return (!pkg.is_empty() && bazel_valid_pkg_path(pkg))
            .then(|| BazelScope::Recursive(join_rel(rel_cwd, pkg)));
    }
    if let Some((pkg, suffix)) = rel.split_once(':')
        && matches!(suffix, "all" | "*")
        && !pkg.is_empty()
        && bazel_valid_pkg_path(pkg)
    {
        return Some(BazelScope::PackageAll(join_rel(rel_cwd, pkg)));
    }
    None
}

/// Finds the nearest Bazel workspace root at or above `cwd` inside `workspace`.
fn bazel_workspace_root(workspace: &Workspace, index: &Index, cwd: &str) -> String {
    let markers = ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE", "REPO.bazel"];
    let mut dir = cwd.to_owned();
    loop {
        if markers.iter().any(|name| {
            let rel = join_rel(&dir, name);
            index.files.contains_key(&rel) || workspace.root.join(&rel).is_file()
        }) {
            return dir;
        }
        if dir.is_empty() {
            break;
        }
        dir = parent(&dir).to_owned();
    }
    if cwd.is_empty()
        || index.files.contains_key("BUILD")
        || index.files.contains_key("BUILD.bazel")
        || workspace.root.join("BUILD").is_file()
        || workspace.root.join("BUILD.bazel").is_file()
    {
        String::new()
    } else {
        cwd.to_owned()
    }
}

/// Checks `.bazelrc` at `runner.root` (when workspace rc files are enabled) for
/// default `common`/`build`/`test` flags that filter targets or suppress output.
fn bazel_facts(workspace: &Workspace, runner: &mut Runner) {
    let ignore_rc = runner
        .bazel
        .as_ref()
        .is_some_and(|cfg| cfg.ignore_workspace_rc);
    if ignore_rc {
        return;
    }
    let rc_rel = join_rel(&runner.root, ".bazelrc");
    match read_config(workspace, &rc_rel) {
        Ok(Some(text)) => {
            for raw in text.lines() {
                let line = raw.split('#').next().unwrap_or("").trim();
                if line.is_empty() {
                    continue;
                }
                let mut words = line.split_whitespace();
                let Some(cmd) = words.next() else {
                    continue;
                };
                if cmd == "import" {
                    runner.discovery.custom = Some(format!(
                        "{rc_rel} imports another bazelrc file whose test rules cannot be verified statically"
                    ));
                    return;
                }
                if !matches!(cmd, "common" | "build" | "test" | "always") {
                    continue;
                }
                for token in words {
                    let (flag, val) = token
                        .split_once('=')
                        .map_or((token, None), |(f, v)| (f, Some(v)));
                    if BAZEL_TEST_SELECT_VALUES.contains(&flag)
                        || BAZEL_TEST_SELECT_PLAIN.contains(&flag)
                        || flag == "--nobuild"
                        || (flag == "--test_summary" && val == Some("none"))
                    {
                        runner.discovery.custom = Some(format!(
                            "{rc_rel} configures default Bazel flag {token}, which can alter test selection or summary output"
                        ));
                        return;
                    }
                }
            }
        }
        Ok(None) => {}
        Err(why) => {
            runner.unreadable = Some(why);
        }
    }
}

/// `bazel [startup_options] test [test_options] [--] <targets...>` and `bazelisk`.
fn bazel_command(
    workspace: &Workspace,
    index: &Index,
    cwd: &str,
    command: &[String],
    offset: usize,
    program: &str,
    rest: &[&str],
) -> Runner {
    let base = command.to_vec();
    let mut prefix: Vec<String> = command[..=offset].to_vec();
    let mut ignore_workspace_rc = false;
    let mut i = 0;
    let mut saw_test = false;

    while i < rest.len() {
        let word = rest[i];
        if word == "test" {
            prefix.push(word.to_owned());
            saw_test = true;
            i += 1;
            break;
        }
        let (flag, inline_val) = word
            .split_once('=')
            .map_or((word, None), |(f, v)| (f, Some(v)));
        if matches!(flag, "-h" | "--help" | "--version") {
            return Runner::unknown(cwd, base, format!("{program} {flag}"));
        }
        if !word.starts_with('-') {
            return Runner::unknown(cwd, base, format!("{program} {word}"));
        }
        if matches!(flag, "--bazelrc" | "--blazerc") {
            let val = if let Some(v) = inline_val {
                v
            } else if i + 1 < rest.len() && rest[i + 1] != "test" {
                i += 1;
                rest[i]
            } else {
                return Runner::unknown(cwd, base, format!("{program} {flag}"));
            };
            if val != "/dev/null" {
                return Runner::unknown(
                    cwd,
                    base,
                    format!("{program} {flag}={val} (custom bazelrc)"),
                );
            }
            if inline_val.is_some() {
                prefix.push(word.to_owned());
            } else {
                prefix.push(flag.to_owned());
                prefix.push(val.to_owned());
            }
            i += 1;
            continue;
        }
        if BAZEL_SAFE_STARTUP_PLAIN.contains(&flag) {
            if matches!(flag, "--noworkspace_rc" | "--ignore_all_rc_files") {
                ignore_workspace_rc = true;
            }
            prefix.push(word.to_owned());
            i += 1;
            continue;
        }
        if BAZEL_SAFE_STARTUP_VALUES.contains(&flag) {
            prefix.push(word.to_owned());
            if inline_val.is_none() {
                if i + 1 >= rest.len() || rest[i + 1] == "test" {
                    return Runner::unknown(cwd, base, format!("{program} {flag}"));
                }
                i += 1;
                prefix.push(rest[i].to_owned());
            }
            i += 1;
            continue;
        }
        // Conservative: reject unknown startup options.
        return Runner::unknown(cwd, base, format!("{program} {flag}"));
    }
    if !saw_test {
        return Runner::unknown(cwd, base, format!("{program} (not bazel test)"));
    }

    let bazel_root = bazel_workspace_root(workspace, index, cwd);
    let rel_cwd = rel_to(cwd, &bazel_root);
    let mut selects: Option<String> = None;
    let mut scopes = Vec::<BazelScope>::new();
    let mut target_count = 0usize;
    let mut after_double_dash = false;

    while i < rest.len() {
        let word = rest[i];
        if !after_double_dash && word == "--" {
            after_double_dash = true;
            prefix.push(word.to_owned());
            i += 1;
            continue;
        }
        if !after_double_dash && word.starts_with('-') {
            // Negative exclusion target patterns like `-//pkg/...` or `-//pkg:t`.
            if word.starts_with("-//") || word.starts_with("-:") || word.starts_with("-@") {
                target_count += 1;
                selects.get_or_insert_with(|| word.to_owned());
                i += 1;
                continue;
            }
            let (flag, inline_val) = word
                .split_once('=')
                .map_or((word, None), |(f, v)| (f, Some(v)));
            if BAZEL_TEST_UNKNOWN.contains(&flag) {
                return Runner::unknown(cwd, base, format!("{program} test {flag}"));
            }
            if flag == "--test_summary" {
                let val = if let Some(v) = inline_val {
                    Some(v)
                } else {
                    rest.get(i + 1).copied()
                };
                if val == Some("none") {
                    return Runner::unknown(
                        cwd,
                        base,
                        format!("{program} test --test_summary=none"),
                    );
                }
            }
            if BAZEL_TEST_SELECT_PLAIN.contains(&flag) {
                selects.get_or_insert_with(|| word.to_owned());
                i += 1;
                continue;
            }
            if BAZEL_TEST_SELECT_VALUES.contains(&flag) {
                selects.get_or_insert_with(|| word.to_owned());
                if inline_val.is_none() && i + 1 < rest.len() {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if BAZEL_TEST_PLAIN.contains(&flag) {
                prefix.push(word.to_owned());
                i += 1;
                continue;
            }
            if BAZEL_TEST_VALUES.contains(&flag) {
                if inline_val.is_some() {
                    prefix.push(word.to_owned());
                    i += 1;
                } else if i + 1 < rest.len() {
                    prefix.push(word.to_owned());
                    i += 1;
                    prefix.push(rest[i].to_owned());
                    i += 1;
                } else {
                    selects.get_or_insert_with(|| word.to_owned());
                    i += 1;
                }
                continue;
            }
            // Unknown test option: treat conservatively as selecting.
            selects.get_or_insert_with(|| word.to_owned());
            i += 1;
            continue;
        }
        // Target pattern (or negative exclusion target after `--`).
        target_count += 1;
        if let Some(scope) = parse_bazel_wildcard_scope(rel_cwd, word) {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        } else {
            selects.get_or_insert_with(|| word.to_owned());
        }
        i += 1;
    }

    if target_count == 0 && selects.is_none() {
        return Runner::unknown(cwd, base, format!("{program} test (no target pattern)"));
    }
    let mut runner = Runner::with_selects(Kind::BazelTest, &bazel_root, base, selects);
    if runner.selects.is_none() {
        runner.bazel = Some(BazelConfig {
            prefix,
            scopes,
            ignore_workspace_rc,
        });
        bazel_facts(workspace, &mut runner);
    }
    runner
}

/// The runner behind a command the user gave after `--`.
fn classify(workspace: &Workspace, index: &Index, cwd: &str, command: &[String]) -> Runner {
    let all: Vec<&str> = command.iter().map(String::as_str).collect();
    let unwrapped = justless_shell::filters::unwrap_tool(&all);
    let offset = all.len() - unwrapped.len();
    let program = unwrapped
        .first()
        .map(|word| {
            Path::new(word)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(word)
        })
        .unwrap_or("");
    let rest = &unwrapped[1.min(unwrapped.len())..];
    let base = command.to_vec();
    let mut runner = match (program, rest) {
        ("cargo", ["test", tail @ ..]) => {
            let mut runner = Runner::with_selects(Kind::Cargo, cwd, base, cargo_selects(tail));
            attach_cargo_facts(
                workspace,
                index,
                &workspace.cwd,
                flag_value(tail, "--manifest-path").as_deref(),
                &mut runner,
            );
            runner
        }
        ("cargo", ["nextest", "run" | "r", tail @ ..]) => {
            if has_flag(tail, &["--list"]) {
                return Runner::unknown(cwd, base, "cargo nextest --list");
            }
            let mut runner = Runner::with_selects(Kind::Nextest, cwd, base, nextest_selects(tail));
            attach_cargo_facts(
                workspace,
                index,
                &workspace.cwd,
                flag_value(tail, "--manifest-path").as_deref(),
                &mut runner,
            );
            runner
        }
        ("cargo", ["nextest", ..]) => Runner::unknown(cwd, base, "cargo nextest"),
        ("pytest" | "py.test", tail) | ("python" | "python3", ["-m", "pytest", tail @ ..]) => {
            if has_flag(
                tail,
                &[
                    "--collect-only",
                    "--co",
                    "--fixtures",
                    "--markers",
                    "--help",
                    "-h",
                    "--version",
                ],
            ) {
                return Runner::unknown(cwd, base, "pytest non-run mode");
            }
            Runner::with_selects(Kind::Pytest, cwd, base, scan_selects(tail, &PYTEST_SPEC))
        }
        ("jest", tail) => {
            if has_flag(tail, &["--watch", "--watchAll"]) {
                return Runner::unknown(cwd, base, "jest in watch mode");
            }
            if has_flag(tail, &["--listTests", "--showConfig"]) {
                return Runner::unknown(cwd, base, "jest listing/config mode");
            }
            Runner::with_selects(Kind::Jest, cwd, base, scan_selects(tail, &JS_SPEC))
        }
        ("vitest", tail) => {
            let tail = match tail {
                ["run", tail @ ..] => tail,
                ["watch" | "dev", ..] => return Runner::unknown(cwd, base, "vitest in watch mode"),
                ["bench" | "list" | "typecheck" | "init", ..] => {
                    return Runner::unknown(cwd, base, format!("vitest {}", tail[0]));
                }
                _ => tail,
            };
            if has_flag(tail, &["--watch", "-w"]) {
                return Runner::unknown(cwd, base, "vitest in watch mode");
            }
            if has_flag(tail, &["--ui"]) {
                return Runner::unknown(cwd, base, "vitest in --ui mode");
            }
            let mut runner =
                Runner::with_selects(Kind::Vitest, cwd, base, scan_selects(tail, &JS_SPEC));
            if !runner.base[offset..]
                .iter()
                .any(|word| word == "run" || word == "--run")
            {
                // Without `run` Vitest watches; insert it so the step ends.
                runner.base.insert(offset + 1, "run".into());
            }
            runner
        }
        ("bun", ["test", tail @ ..]) => {
            if has_flag(tail, &["--watch"]) {
                return Runner::unknown(cwd, base, "bun test in watch mode");
            }
            Runner::with_selects(Kind::Bun, cwd, base, bun_selects(tail))
        }
        ("node", tail) if is_node_test_command(tail) => {
            if has_flag(tail, &["--watch"]) {
                return Runner::unknown(cwd, base, "node --test in watch mode");
            }
            Runner::with_selects(Kind::NodeTest, cwd, base, node_test_selects(tail))
        }
        ("playwright", ["test", tail @ ..]) => {
            if has_flag(tail, &["--ui", "--debug"]) {
                return Runner::unknown(cwd, base, "playwright test interactive mode");
            }
            if has_flag(tail, &["--list"]) {
                return Runner::unknown(cwd, base, "playwright test --list");
            }
            Runner::with_selects(Kind::Playwright, cwd, base, playwright_selects(tail))
        }
        ("mocha", tail) => mocha_command(workspace, cwd, base, tail),
        ("yarn" | "pnpm", ["mocha", tail @ ..]) => mocha_command(workspace, cwd, base, tail),
        ("deno", ["test", tail @ ..]) => {
            if has_flag(tail, &["--watch", "--watch-hmr"]) {
                return Runner::unknown(cwd, base, "deno test in watch mode");
            }
            if has_flag(tail, &["--doc", "--no-run", "--help", "-h"]) {
                return Runner::unknown(cwd, base, "deno test non-subsettable mode");
            }
            Runner::with_selects(Kind::DenoTest, cwd, base, scan_selects(tail, &DENO_SPEC))
        }
        ("dart" | "flutter", ["test", tail @ ..]) => {
            if has_flag(
                tail,
                &["--help", "-h", "--pause-after-load", "--start-paused"],
            ) {
                return Runner::unknown(cwd, base, format!("{program} test interactive/help mode"));
            }
            Runner::with_selects(Kind::DartTest, cwd, base, scan_selects(tail, &DART_SPEC))
        }
        ("rspec", tail) => {
            if has_flag(tail, &["--dry-run", "--init"]) {
                return Runner::unknown(cwd, base, "rspec non-run mode");
            }
            Runner::with_selects(Kind::Rspec, cwd, base, rspec_selects(tail))
        }
        ("rails", ["test", tail @ ..]) => minitest_command(cwd, base, tail),
        ("ruby", [script, "test", tail @ ..]) if basename(script) == "rails" => {
            minitest_command(cwd, base, tail)
        }
        ("rails", [subcmd, ..]) if subcmd.starts_with("test:") => {
            Runner::with_selects(Kind::Minitest, cwd, base, Some((*subcmd).to_owned()))
        }
        ("ruby", [script, subcmd, ..])
            if basename(script) == "rails" && subcmd.starts_with("test:") =>
        {
            Runner::with_selects(Kind::Minitest, cwd, base, Some((*subcmd).to_owned()))
        }
        ("rake", ["test", tail @ ..]) => rake_test_command(workspace, index, cwd, base, tail),
        ("rake", [subcmd, ..]) if subcmd.starts_with("test:") => {
            Runner::with_selects(Kind::Minitest, cwd, base, Some((*subcmd).to_owned()))
        }
        ("go", ["test", tail @ ..]) => {
            Runner::with_selects(Kind::Go, cwd, base, scan_selects(tail, &GO_SPEC))
        }
        ("zig", ["test", tail @ ..]) => zig_test_command(workspace, cwd, base, tail),
        ("zig", ["build", "test", tail @ ..]) => {
            if has_flag(tail, &["-h", "--help"]) {
                return Runner::unknown(cwd, base, "zig build test --help");
            }
            let mut runner = Runner::new(Kind::ZigTest, cwd.to_owned(), base);
            runner.zig = Some(ZigConfig {
                target_file: None,
                is_build: true,
            });
            runner
        }
        ("dotnet", ["test", tail @ ..]) => dotnet_command(workspace, index, cwd, base, tail),
        ("mvn" | "mvnw" | "mvnd", tail) => maven_command(workspace, cwd, base, tail),
        ("gradle" | "gradlew", tail) => gradle_command(workspace, cwd, base, tail),
        ("sbt", tail) => sbt_command(workspace, index, cwd, base, tail),
        ("phpunit", tail) => phpunit_command(workspace, cwd, base, tail),
        ("php", [script, tail @ ..]) if basename(script) == "phpunit" => {
            phpunit_command(workspace, cwd, base, tail)
        }
        ("mix", ["test", tail @ ..]) => mix_command(workspace, cwd, base, tail),
        ("swift", ["test", tail @ ..]) => swift_command(workspace, cwd, base, tail),
        ("ctest", tail) => ctest_command(workspace, index, cwd, base, tail),
        ("bazel" | "bazelisk", rest) => {
            bazel_command(workspace, index, cwd, command, offset, program, rest)
        }
        ("npm" | "pnpm" | "yarn", ["test"] | ["run", "test"] | ["t"])
        | ("bun", ["run", "test"] | ["t"]) => script_runner(workspace, cwd, program, base),
        _ => {
            let reason = justless_state::history::label(&all)
                .split(' ')
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            Runner::unknown(cwd, base, reason)
        }
    };
    if runner.kind == Kind::Pytest {
        pytest_configure(workspace, &mut runner);
    }
    runner
}

fn has_flag(tail: &[&str], flags: &[&str]) -> bool {
    tail.iter().take_while(|word| **word != "--").any(|word| {
        let flag = word.split_once('=').map_or(*word, |(flag, _)| flag);
        flags.contains(&flag)
    })
}

/// Reads pytest's options from the nearest configuration at or above the root.
/// `addopts` there or in `PYTEST_ADDOPTS` joins the command line, so an option
/// in it that narrows the suite keeps the command as given. A configuration
/// file that cannot be read runs the whole suite.
fn pytest_configure(workspace: &Workspace, runner: &mut Runner) {
    let mut directory = runner.root.clone();
    loop {
        match pytest_options(workspace, &directory) {
            Ok(Some(config)) => {
                runner.python_files = config.files;
                runner.testpaths = config.paths;
                if runner.selects.is_none() {
                    runner.selects = addopts_selects(
                        config.addopts.as_deref(),
                        &format!("{} addopts", config.source),
                    );
                }
                break;
            }
            Ok(None) => {}
            // Options pytest would read are unknown, so the whole suite runs.
            Err(why) => {
                runner.unreadable.get_or_insert(why);
                break;
            }
        }
        if directory.is_empty() {
            break;
        }
        directory = parent(&directory).to_owned();
    }
    if runner.selects.is_none()
        && let Ok(raw) = std::env::var("PYTEST_ADDOPTS")
    {
        runner.selects = addopts_selects(shlex::split(&raw).as_deref(), "PYTEST_ADDOPTS");
    }
}

/// The word of pytest `addopts` from `label` that selects tests, as on the
/// command line, or the whole option when it does not split into words.
fn addopts_selects(words: Option<&[String]>, label: &str) -> Option<String> {
    let Some(words) = words else {
        return Some(format!("{label} that do not split into words"));
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    scan_selects(&words, &PYTEST_SPEC).map(|word| format!("{word} in {label}"))
}

fn append_tail(prefix: &[&str], tail: &[&str]) -> Vec<String> {
    prefix.iter().chain(tail).map(|s| (*s).to_owned()).collect()
}

/// Resolve a plain `package.json` `scripts.test` string into a known JS runner.
/// Returns `Err(reason)` for recognized non-subsettable modes and `Ok(None)`
/// for unrecognized or compound shell scripts.
fn resolve_script(
    directory: &str,
    script: &str,
    allow_jest_vitest: bool,
) -> std::result::Result<Option<Runner>, &'static str> {
    let plain = !script.contains(['&', '|', ';', '>', '<', '$', '`', '(', '"', '\''])
        && !script.split_whitespace().any(|word| word.contains('='));
    let Some(parts) = plain.then(|| shlex::split(script)).flatten() else {
        return Ok(None);
    };
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    let unwrapped = justless_shell::filters::unwrap_tool(&refs);
    match unwrapped {
        ["jest", tail @ ..] if allow_jest_vitest => {
            if has_flag(
                tail,
                &["--watch", "--watchAll", "--listTests", "--showConfig"],
            ) {
                return Err("jest watch/list");
            }
            Ok(Some(Runner::with_selects(
                Kind::Jest,
                directory,
                append_tail(&["node_modules/.bin/jest"], tail),
                scan_selects(tail, &JS_SPEC),
            )))
        }
        ["vitest", tail @ ..] if allow_jest_vitest => {
            let tail = match tail {
                ["run", rest @ ..] => rest,
                [
                    "watch" | "dev" | "bench" | "list" | "typecheck" | "init",
                    ..,
                ] => {
                    return Err("vitest watch");
                }
                _ => tail,
            };
            if has_flag(tail, &["--watch", "-w", "--ui"]) {
                return Err("vitest watch");
            }
            Ok(Some(Runner::with_selects(
                Kind::Vitest,
                directory,
                append_tail(&["node_modules/.bin/vitest", "run"], tail),
                scan_selects(tail, &JS_SPEC),
            )))
        }
        ["bun", "test", tail @ ..] => {
            if has_flag(tail, &["--watch"]) {
                return Err("bun test watch");
            }
            Ok(Some(Runner::with_selects(
                Kind::Bun,
                directory,
                append_tail(&["bun", "test"], tail),
                bun_selects(tail),
            )))
        }
        ["node", tail @ ..] if is_node_test_command(tail) => {
            if has_flag(tail, &["--watch"]) {
                return Err("node --test watch");
            }
            Ok(Some(Runner::with_selects(
                Kind::NodeTest,
                directory,
                append_tail(&["node"], tail),
                node_test_selects(tail),
            )))
        }
        ["playwright", "test", tail @ ..] => {
            if has_flag(tail, &["--ui", "--debug", "--list"]) {
                return Err("playwright interactive");
            }
            Ok(Some(Runner::with_selects(
                Kind::Playwright,
                directory,
                append_tail(&["node_modules/.bin/playwright", "test"], tail),
                playwright_selects(tail),
            )))
        }
        [prog, tail @ ..] if basename(prog) == "mocha" => {
            match mocha_scan_runner(
                directory,
                append_tail(&["node_modules/.bin/mocha"], tail),
                tail,
            ) {
                Ok(runner) => Ok(Some(runner)),
                Err(_) => Err("mocha watch/help"),
            }
        }
        ["yarn" | "pnpm", "mocha", tail @ ..] => {
            match mocha_scan_runner(
                directory,
                append_tail(&["node_modules/.bin/mocha"], tail),
                tail,
            ) {
                Ok(runner) => Ok(Some(runner)),
                Err(_) => Err("mocha watch/help"),
            }
        }
        ["deno", "test", tail @ ..] => {
            if has_flag(
                tail,
                &[
                    "--watch",
                    "--watch-hmr",
                    "--doc",
                    "--no-run",
                    "--help",
                    "-h",
                ],
            ) {
                return Err("deno test");
            }
            Ok(Some(Runner::with_selects(
                Kind::DenoTest,
                directory,
                append_tail(&["deno", "test"], tail),
                scan_selects(tail, &DENO_SPEC),
            )))
        }
        _ => Ok(None),
    }
}

/// `npm test` and friends: a plain `jest`, `vitest`, `bun test`, `node --test`,
/// or `playwright test` script is resolved directly with its flags; anything
/// else is run unchanged.
fn script_runner(workspace: &Workspace, cwd: &str, program: &str, base: Vec<String>) -> Runner {
    let script =
        justless_core::text::read_regular_to_string(&workspace.root.join(cwd).join("package.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|json| json["scripts"]["test"].as_str().map(str::to_owned));
    if let Some(script) = script.as_deref() {
        match resolve_script(cwd, script, true) {
            Ok(Some(mut runner)) => {
                if runner.kind == Kind::Mocha && runner.selects.is_none() {
                    mocha_facts(workspace, &mut runner);
                }
                return runner;
            }
            Err(reason) => return Runner::unknown(cwd, base, format!("{program} test ({reason})")),
            Ok(None) => {}
        }
    }
    Runner::unknown(cwd, base, format!("{program} test"))
}

fn flag_value(words: &[&str], flag: &str) -> Option<String> {
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        if *word == "--" {
            return None;
        }
        if *word == flag {
            return iter.next().map(|value| (*value).to_owned());
        }
        if let Some(value) = word.strip_prefix(&format!("{flag}=")) {
            return Some(value.to_owned());
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Dash {
    None,
    Stop,
    ReturnNext,
    Libtest,
}

struct ArgSpec {
    values: &'static [&'static str],
    extra_values: &'static [&'static str],
    selects: &'static [&'static str],
    extra_selects: &'static [&'static str],
    short_prefixes: &'static [&'static str],
    opt_digit_flag: Option<&'static str>,
    ignore_positional: Option<&'static str>,
    dash: Dash,
    double_dash_alias: bool,
}

const BASE_SPEC: ArgSpec = ArgSpec {
    values: &[],
    extra_values: &[],
    selects: &[],
    extra_selects: &[],
    short_prefixes: &[],
    opt_digit_flag: None,
    ignore_positional: None,
    dash: Dash::None,
    double_dash_alias: false,
};

fn short_cluster_selects(word: &str, spec: &ArgSpec) -> bool {
    if spec.short_prefixes.is_empty() || !word.starts_with('-') || word.starts_with("--") {
        return false;
    }
    if spec
        .short_prefixes
        .iter()
        .any(|p| word.starts_with(p) && word.len() > p.len())
    {
        return true;
    }
    // Scan bundled short flags (e.g. RSpec `-befoo`, Playwright `-xgfoo`), stopping
    // once a short value flag (e.g. RSpec `-fexample`) consumes the rest of the word.
    let bytes = word.as_bytes();
    for &b in &bytes[1..] {
        if !b.is_ascii_alphanumeric() {
            break;
        }
        let flag = [b'-', b];
        let flag_str = std::str::from_utf8(&flag).unwrap_or("");
        if spec.short_prefixes.contains(&flag_str) {
            return true;
        }
        if spec.values.contains(&flag_str) || spec.extra_values.contains(&flag_str) {
            break;
        }
    }
    false
}

fn scan_selects(tail: &[&str], spec: &ArgSpec) -> Option<String> {
    let mut words = tail.iter().enumerate().peekable();
    while let Some((idx, word)) = words.next() {
        if *word == "--" {
            match spec.dash {
                Dash::None => continue,
                Dash::Stop => break,
                Dash::ReturnNext => return words.next().map(|(_, next)| (*next).to_owned()),
                Dash::Libtest => return scan_selects(&tail[idx + 1..], &LIBTEST_SPEC),
            }
        }
        let raw_flag = word.split_once('=').map_or(*word, |(f, _)| f);
        let flag = if spec.double_dash_alias && raw_flag.starts_with("--") {
            &raw_flag[1..]
        } else {
            raw_flag
        };
        if spec.selects.contains(&flag)
            || spec.extra_selects.contains(&flag)
            || short_cluster_selects(word, spec)
        {
            return Some((*word).to_owned());
        }
        if spec.opt_digit_flag == Some(*word) {
            if words
                .peek()
                .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                words.next();
            }
            continue;
        }
        let has_inline_value = word.contains('=');
        if !has_inline_value && (spec.values.contains(&flag) || spec.extra_values.contains(&flag)) {
            words.next();
            continue;
        }
        if !word.starts_with('-') && spec.ignore_positional != Some(*word) {
            return Some((*word).to_owned());
        }
    }
    None
}

/// Cargo options that take a separate value.
const CARGO_VALUES: &[&str] = &[
    "--features",
    "-F",
    "--target",
    "--target-dir",
    "-j",
    "--jobs",
    "--manifest-path",
    "--profile",
    "--color",
    "--message-format",
    "--config",
    "-Z",
    "--lockfile-path",
];

const CARGO_SELECTS: &[&str] = &[
    "-p",
    "--package",
    "--workspace",
    "--all",
    "--exclude",
    "--lib",
    "--bin",
    "--bins",
    "--test",
    "--tests",
    "--example",
    "--examples",
    "--bench",
    "--benches",
    "--all-targets",
    "--doc",
];

const LIBTEST_SPEC: ArgSpec = ArgSpec {
    values: &[
        "--test-threads",
        "--color",
        "--format",
        "-Z",
        "--logfile",
        "--report-time",
        "--shuffle-seed",
    ],
    selects: &["--exact", "--skip", "--ignored", "--include-ignored"],
    ..BASE_SPEC
};

const CARGO_SPEC: ArgSpec = ArgSpec {
    values: CARGO_VALUES,
    selects: CARGO_SELECTS,
    short_prefixes: &["-p"],
    dash: Dash::Libtest,
    ..BASE_SPEC
};

const NEXTEST_SPEC: ArgSpec = ArgSpec {
    values: CARGO_VALUES,
    extra_values: &[
        "-P",
        "--profile",
        "--cargo-profile",
        "--build-jobs",
        "--config-file",
        "--user-config-file",
        "--tool-config-file",
        "--override-version-check",
        "--test-threads",
        "--retries",
        "--status-level",
        "--final-status-level",
        "--failure-output",
        "--success-output",
        "--no-tests",
        "--hide-progress-bar",
        "--show-progress",
        "--max-fail",
        "--workspace-remap",
        "--target-dir-remap",
        "--cargo-metadata",
        "--binaries-metadata",
        "--extract-to",
        "--cargo-message-format",
        "--message-format-version",
        "--stress-count",
        "--stress-duration",
        "--target-runner",
    ],
    selects: CARGO_SELECTS,
    extra_selects: &[
        "-E",
        "--filterset",
        "--filter-expr",
        "--default-filter",
        "--run-ignored",
        "--partition",
        "--archive-file",
        "--rerun",
    ],
    short_prefixes: &["-p", "-E"],
    dash: Dash::Libtest,
    ..BASE_SPEC
};

const BUN_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-t",
        "--test-name-pattern",
        "--timeout",
        "--concurrency",
        "--max-concurrency",
        "--rerun-each",
        "--reporter",
        "--reporter-outfile",
        "--preload",
        "-r",
        "--cwd",
        "--config",
        "-c",
        "--env-file",
        "--seed",
        "--coverage-reporter",
        "--coverage-dir",
        "--coverage-threshold",
    ],
    selects: &["--only", "--todo"],
    opt_digit_flag: Some("--bail"),
    dash: Dash::ReturnNext,
    ..BASE_SPEC
};

const NODE_TEST_VALUES: &[&str] = &[
    "--test-reporter",
    "--test-reporter-destination",
    "--test-concurrency",
    "--test-timeout",
    "--test-coverage-branches",
    "--test-coverage-functions",
    "--test-coverage-lines",
    "--test-coverage-include",
    "--test-coverage-exclude",
    "--test-global-setup",
    "--test-rerun-failures",
    "--import",
    "-r",
    "--require",
    "--loader",
    "--experimental-loader",
    "--conditions",
    "-C",
    "--env-file",
    "--env-file-if-exists",
    "--max-old-space-size",
    "--cpu-prof-dir",
    "--diagnostic-dir",
];

const NODE_TEST_SPEC: ArgSpec = ArgSpec {
    values: NODE_TEST_VALUES,
    selects: &[
        "--test-name-pattern",
        "--test-skip-pattern",
        "--test-only",
        "--test-shard",
    ],
    dash: Dash::ReturnNext,
    ..BASE_SPEC
};

const PLAYWRIGHT_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-c",
        "--config",
        "--project",
        "--reporter",
        "-j",
        "--workers",
        "--retries",
        "--timeout",
        "--global-timeout",
        "--max-failures",
        "--output",
        "--trace",
        "--repeat-each",
        "--tsconfig",
    ],
    selects: &[
        "-g",
        "--grep",
        "--grep-invert",
        "--shard",
        "--last-failed",
        "--only-changed",
    ],
    short_prefixes: &["-g"],
    dash: Dash::ReturnNext,
    ..BASE_SPEC
};

const DENO_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-c",
        "--config",
        "--import-map",
        "--lock",
        "--cert",
        "--seed",
        "--reporter",
        "--junit-path",
        "--location",
        "--env-file",
        "--v8-flags",
        "--preload",
        "--conditions",
        "-L",
        "--log-level",
        "-j",
        "--jobs",
        "--ext",
    ],
    selects: &["--filter", "--ignore"],
    // In `deno test [OPTIONS] [FILES...] [-- SCRIPT_ARGS...]`, anything
    // after `--` is forwarded to `Deno.args`, not treated as test files.
    dash: Dash::Stop,
    ..BASE_SPEC
};

const DART_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-r",
        "--reporter",
        "-p",
        "--platform",
        "-P",
        "--preset",
        "-j",
        "--concurrency",
        "--timeout",
        "--file-reporter",
        "--coverage-path",
        "--dart-define",
        "--dart-define-from-file",
        "--flavor",
        "--test-randomize-ordering-seed",
        "-d",
        "--device-id",
        "--compiler",
    ],
    selects: &[
        "-n",
        "--name",
        "-N",
        "--plain-name",
        "-t",
        "--tags",
        "-x",
        "--exclude-tags",
        "--total-shards",
        "--shard-index",
    ],
    short_prefixes: &["-n", "-N", "-t", "-x"],
    dash: Dash::ReturnNext,
    ..BASE_SPEC
};

const RSPEC_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-f",
        "--format",
        "-o",
        "--out",
        "-I",
        "-r",
        "--require",
        "-O",
        "--options",
        "--order",
        "--seed",
        "--deprecation-out",
        "--failure-exit-code",
        "--error-exit-code",
    ],
    // `--pattern`, `--exclude-pattern` and `--default-path` decide which
    // spec files the command loads, so appended files could escape them.
    selects: &[
        "-e",
        "--example",
        "-E",
        "--example-matches",
        "-t",
        "--tag",
        "--only-failures",
        "--next-failure",
        "--examples",
        "-P",
        "--pattern",
        "--exclude-pattern",
        "--default-path",
    ],
    short_prefixes: &["-e", "-E", "-t", "-P"],
    dash: Dash::ReturnNext,
    ..BASE_SPEC
};

const PYTEST_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-m",
        "-c",
        "-o",
        "-p",
        "-n",
        "--rootdir",
        "--confcutdir",
        "--basetemp",
        "--tb",
        "--maxfail",
        "--durations",
        "--color",
        "--junitxml",
        "--cov",
        "--cov-report",
        "--cov-config",
        "--cov-fail-under",
        "--log-level",
        "--log-cli-level",
        "--log-file",
        "--log-file-level",
        "--log-format",
        "--log-date-format",
        "--capture",
        "--durations-min",
        "--junit-prefix",
        "--import-mode",
        "--timeout",
        "--reruns",
        "--reruns-delay",
        "--dist",
        "--html",
        "-W",
        "-r",
    ],
    // `-k`, `--deselect` and `--ignore[-glob]` drop tests or files from the
    // run, so a subset that names files could run one the command skips.
    selects: &[
        "--lf",
        "--last-failed",
        "--ff",
        "--failed-first",
        "--sw",
        "--stepwise",
        "--pyargs",
        "-k",
        "--deselect",
        "--ignore",
        "--ignore-glob",
    ],
    short_prefixes: &["-k"],
    ..BASE_SPEC
};

const JS_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-t",
        "--testNamePattern",
        "-c",
        "--config",
        "-r",
        "--reporter",
        "--reporters",
        "--maxWorkers",
        "-w",
        "--project",
        "--environment",
        "--testTimeout",
        "--outputFile",
        "--root",
        "--dir",
    ],
    selects: &[
        "--testPathPattern",
        "--testPathPatterns",
        "--findRelatedTests",
        "--onlyChanged",
        "-o",
        "--changedSince",
        "--lastCommit",
        "--related",
        "--changed",
        "--shard",
        "--onlyFailures",
        "-f",
        "--selectProjects",
    ],
    short_prefixes: &["-o", "-f"],
    ..BASE_SPEC
};

const GO_SPEC: ArgSpec = ArgSpec {
    values: &[
        "-count",
        "-timeout",
        "-p",
        "-parallel",
        "-tags",
        "-cpu",
        "-coverprofile",
        "-covermode",
        "-coverpkg",
        "-exec",
        "-o",
        "-bench",
        "-benchtime",
        "-shuffle",
        "-ldflags",
        "-gcflags",
        "-mod",
        "-vet",
    ],
    selects: &[
        "-run",
        "-skip",
        "-list",
        "-fuzz",
        "-args",
        "-test.run",
        "-test.skip",
        "-test.list",
        "-test.fuzz",
    ],
    ignore_positional: Some("./..."),
    dash: Dash::ReturnNext,
    double_dash_alias: true,
    ..BASE_SPEC
};

fn cargo_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &CARGO_SPEC)
}

fn nextest_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &NEXTEST_SPEC)
}

fn bun_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &BUN_SPEC)
}

fn is_node_test_command(tail: &[&str]) -> bool {
    let mut saw_test = false;
    let mut words = tail.iter();
    while let Some(word) = words.next() {
        if *word == "--" {
            break;
        }
        let flag = word.split_once('=').map_or(*word, |(flag, _)| flag);
        if matches!(flag, "-e" | "--eval" | "-p" | "--print" | "-c" | "--check") {
            return false;
        }
        if *word == "--test" {
            saw_test = true;
            continue;
        }
        if NODE_TEST_VALUES.contains(word) {
            words.next();
        }
    }
    saw_test
}

fn node_test_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &NODE_TEST_SPEC)
}

fn playwright_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &PLAYWRIGHT_SPEC)
}

fn rspec_selects(tail: &[&str]) -> Option<String> {
    scan_selects(tail, &RSPEC_SPEC)
}

/// What the runner's archived output says ran.
#[derive(Default, Debug)]
pub struct Tally {
    /// Tests that reported a result.
    pub ran: usize,
    pub failed: Vec<String>,
    pub ignored: usize,
    /// Whether any outcome line was recognized at all.
    pub known: bool,
    /// Reported test names by target key (Cargo: the test binary's crate name).
    pub names: BTreeMap<String, BTreeSet<String>>,
    /// Tests each target's summary line reports, passed, failed or ignored.
    /// Under `cargo test -q` libtest prints counts but no names.
    pub counts: BTreeMap<String, usize>,
    /// Doc-test result lines.
    pub doctests: usize,
    /// Go packages served from the test cache, and packages that ran.
    pub cached: usize,
    pub packages: usize,
    /// pytest node IDs it could not find.
    pub not_found: Vec<String>,
    /// Cargo and pytest: each failing test with its target key and what the
    /// runner said about it. pytest `ERROR` lines count here, not in `failed`.
    pub failures: Vec<Failure>,
    /// Whether the runner explicitly reported that no tests matched the selection.
    pub no_tests_matched: bool,
    /// Non-test suite/load/compile errors reported by the runner (never widened as 0-ran).
    pub errors: usize,
    /// Test files the runner reported running: Jest suites, Vitest test files,
    /// Bun files. `None` when it printed no such count.
    pub files: Option<usize>,
}

/// A failing test and the runner's message about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Failure {
    /// The target key, as in [`Tally::names`]; empty for pytest.
    pub target: String,
    pub name: String,
    /// Cargo: the test's block under `failures:`; pytest: the reason on its
    /// summary line. Empty when the runner printed none.
    pub message: String,
}

impl Tally {
    fn failure(&mut self, target: &str, name: &str) -> &mut Failure {
        let at = match self
            .failures
            .iter()
            .position(|failure| failure.target == target && failure.name == name)
        {
            Some(at) => at,
            None => {
                self.failures.push(Failure {
                    target: target.to_owned(),
                    name: name.to_owned(),
                    message: String::new(),
                });
                self.failures.len() - 1
            }
        };
        &mut self.failures[at]
    }

    fn push_failed(&mut self, name: &str) {
        if !name.is_empty() && !self.failed.iter().any(|known| known == name) {
            self.failed.push(name.to_owned());
        }
    }

    fn mark_empty_if_zero(&mut self) {
        if self.known
            && self.ran == 0
            && self.ignored == 0
            && self.errors == 0
            && self.failed.is_empty()
        {
            self.no_tests_matched = true;
        }
    }
}

/// Reads a finished step's archived streams.
pub fn tally(kind: Kind, stdout: &str, stderr: &str) -> Tally {
    let combined = || format!("{stdout}\n{stderr}");
    match kind {
        Kind::Cargo => cargo_tally(stdout, stderr),
        Kind::Nextest => nextest_tally(stdout, stderr),
        Kind::Pytest => pytest_tally(&combined()),
        Kind::Jest | Kind::Vitest => js_tally(&combined()),
        Kind::Bun => bun_tally(&combined()),
        Kind::NodeTest => node_test_tally(&combined()),
        Kind::Playwright => playwright_tally(&combined()),
        Kind::Mocha => mocha_tally(&combined()),
        Kind::DenoTest => deno_tally(&combined()),
        Kind::DartTest => dart_tally(&combined()),
        Kind::Rspec => rspec_tally(&combined()),
        Kind::Minitest => minitest_tally(&combined()),
        Kind::Go => go_tally(stdout),
        Kind::Dotnet => dotnet_tally(&combined()),
        Kind::Maven => maven_tally(&combined()),
        Kind::Gradle => gradle_tally(&combined()),
        Kind::Sbt => sbt_tally(&combined()),
        Kind::Phpunit => phpunit_tally(&combined()),
        Kind::Mix => mix_tally(&combined()),
        Kind::Swift => swift_tally(&combined()),
        Kind::ZigTest => zig_tally(&combined()),
        Kind::BazelTest => bazel_tally(&combined()),
        Kind::Ctest => ctest_tally(&combined()),
        Kind::Command => {
            let both = combined();
            let parsers: [&dyn Fn() -> Tally; 23] = [
                &|| cargo_tally(stdout, stderr),
                &|| nextest_tally(stdout, stderr),
                &|| pytest_tally(&both),
                &|| js_tally(&both),
                &|| bun_tally(&both),
                &|| node_test_tally(&both),
                &|| playwright_tally(&both),
                &|| mocha_tally(&both),
                &|| deno_tally(&both),
                &|| dart_tally(&both),
                &|| rspec_tally(&both),
                &|| minitest_tally(&both),
                &|| dotnet_tally(&both),
                &|| maven_tally(&both),
                &|| gradle_tally(&both),
                &|| sbt_tally(&both),
                &|| phpunit_tally(&both),
                &|| mix_tally(&both),
                &|| swift_tally(&both),
                &|| zig_tally(&both),
                &|| bazel_tally(&both),
                &|| ctest_tally(&both),
                &|| go_tally(stdout),
            ];
            let mut last = Tally::default();
            for parse in parsers {
                last = parse();
                if last.known {
                    return last;
                }
            }
            last
        }
    }
}

/// Parses `PASS`/`FAIL`/`TIMEOUT`/`SKIP`/`FLAKY` and `Summary [...]` lines from
/// `cargo nextest run`. Nextest writes its status stream to stderr (or stdout
/// when merged), and repeats `FAIL` lines after `Summary`, so outcomes are
/// deduplicated per `(binary_id, test_name)`.
fn nextest_tally(stdout: &str, stderr: &str) -> Tally {
    const BOUNDARIES: &[&str] = &["Summary [", "--- STDOUT:", "--- STDERR:"];
    let mut tally = Tally::default();
    let mut seen = BTreeSet::<(String, String)>::new();
    // Each test's latest outcome, with the order it first appeared in: a retried
    // test's last attempt decides it, and the run's closing list repeats it.
    let mut latest = BTreeMap::<(String, String), (usize, bool)>::new();
    let mut summary_run = 0usize;
    let mut summary_skipped = 0usize;
    let mut saw_summary = false;
    let mut output: Option<(String, String, Vec<String>)> = None;

    let finish_output = |tally: &mut Tally, output: &mut Option<(String, String, Vec<String>)>| {
        if let Some((target, name, lines)) = output.take() {
            let text = lines.join("\n").trim().to_owned();
            if !text.is_empty() {
                let failure = tally.failure(&target, &name);
                if !failure.message.is_empty() {
                    failure.message.push('\n');
                }
                failure.message.push_str(&text);
            }
        }
    };

    for text in [stderr, stdout] {
        finish_output(&mut tally, &mut output);
        for raw in text.lines() {
            let line = justless_core::view_util::strip_ansi_cow(raw);
            let trimmed = line.trim();
            let outcome = justless_reports::cargo_tests::nextest_status(trimmed);
            if BOUNDARIES.iter().any(|p| trimmed.starts_with(p))
                || outcome.is_some()
                || (trimmed.len() >= 6 && trimmed.bytes().all(|b| b == b'-'))
            {
                finish_output(&mut tally, &mut output);
            }
            if let Some(rest) = trimmed
                .strip_prefix("--- STDOUT:")
                .or_else(|| trimmed.strip_prefix("--- STDERR:"))
                .and_then(|s| s.strip_suffix(" ---"))
                .map(str::trim)
                && let Some((binary, name)) = split_nextest_target_name(rest)
            {
                output = Some((binary.to_owned(), name.to_owned(), Vec::new()));
                continue;
            }
            if let Some((_, _, lines)) = &mut output {
                lines.push(line.into_owned());
                continue;
            }
            if trimmed.starts_with("Summary [")
                && let Some((_, rest)) = trimmed.split_once("] ")
                && (rest.contains(" tests run:") || rest.contains(" test run:"))
            {
                tally.known = true;
                saw_summary = true;
                let ran = count_before_any(rest, &["tests", "test"]).unwrap_or(0);
                let skipped = count_before(rest, "skipped").unwrap_or(0);
                summary_run += ran;
                summary_skipped += skipped;
                *tally.counts.entry("*".into()).or_default() += ran + skipped;
                if ran == 0 && skipped == 0 {
                    tally.no_tests_matched = true;
                }
                continue;
            }
            if trimmed.contains("no tests to run")
                && (trimmed.starts_with("error:") || trimmed.starts_with("WARN"))
            {
                tally.no_tests_matched = true;
                continue;
            }
            if let Some(outcome) = outcome
                && let Some((binary, name)) = split_nextest_target_name(outcome.target)
            {
                tally.known = true;
                let key = (binary.to_owned(), name.to_owned());
                if outcome.skipped {
                    if seen.insert(key) {
                        tally.ignored += 1;
                    }
                    continue;
                }
                if seen.insert(key.clone()) {
                    tally.ran += 1;
                    tally
                        .names
                        .entry(binary.to_owned())
                        .or_default()
                        .insert(name.to_owned());
                }
                let order = latest.len();
                latest.entry(key).or_insert((order, false)).1 = outcome.failed;
            }
        }
        finish_output(&mut tally, &mut output);
    }
    let mut failed: Vec<_> = latest.iter().filter(|(_, (_, failed))| *failed).collect();
    failed.sort_by_key(|(_, (order, _))| *order);
    for ((binary, name), _) in failed {
        tally.failed.push(name.clone());
        tally.failure(binary, name);
    }
    // The output of a test that ended passing, such as a flaky one's failed
    // attempt, is not a failure.
    tally.failures.retain(|failure| {
        latest
            .get(&(failure.target.clone(), failure.name.clone()))
            .is_none_or(|(_, failed)| *failed)
    });
    tally.failures.sort_by_key(|failure| {
        latest
            .get(&(failure.target.clone(), failure.name.clone()))
            .map_or(usize::MAX, |(order, _)| *order)
    });
    if saw_summary {
        tally.ran = tally.ran.max(summary_run);
        tally.ignored = tally.ignored.max(summary_skipped);
    }
    tally
}

fn split_nextest_target_name(text: &str) -> Option<(&str, &str)> {
    let mut parts = text.split_whitespace();
    let binary = parts.next()?;
    let name = parts.next()?;
    (!binary.is_empty() && !name.is_empty()).then_some((binary, name))
}

/// Pairs each `running N tests` block on stdout with the k-th `Running` or
/// `Doc-tests` line on stderr, so names are attributed to their test binary.
fn cargo_tally(stdout: &str, stderr: &str) -> Tally {
    let mut tally = Tally::default();
    let binaries: Vec<String> = stderr
        .lines()
        .filter_map(|raw| {
            let clean = justless_core::view_util::strip_ansi_cow(raw);
            let line = clean.trim();
            if let Some(rest) = line.strip_prefix("Running ") {
                // `Running unittests src/lib.rs (target/debug/deps/ledger_core-1a2b)`
                let binary = rest.rsplit_once('(')?.1.trim_end_matches(')');
                let stem = Path::new(binary).file_name()?.to_str()?;
                let name = stem.rsplit_once('-').map_or(stem, |(name, _)| name);
                Some(name.replace('-', "_"))
            } else {
                line.strip_prefix("Doc-tests ")
                    .map(|name| format!("doc:{}", name.replace('-', "_")))
            }
        })
        .collect();
    let stdout_lines: Vec<String> = stdout
        .lines()
        .map(|raw| justless_core::view_util::strip_ansi_cow(raw).into_owned())
        .collect();
    let blocks = stdout_lines
        .iter()
        .filter(|line| {
            line.starts_with("running ") && line.ends_with(" test")
                || line.starts_with("running ") && line.ends_with(" tests")
        })
        .count();
    let paired = blocks == binaries.len();
    let mut block = 0usize;
    let mut current = String::from("*");
    // Tests the current block reported by name, to add what only its summary counts.
    let mut named = 0usize;
    // The `---- NAME stdout ----` block being read: its target, name and lines.
    let mut output: Option<(String, String, Vec<&str>)> = None;
    for line in &stdout_lines {
        let line = line.as_str();
        if output.is_some()
            && (line == "failures:"
                || line.starts_with("test result:")
                || line.starts_with("running ")
                || line.starts_with("---- "))
            && let Some((target, name, lines)) = output.take()
        {
            tally.failure(&target, &name).message = lines.join("\n").trim().to_owned();
        }
        if let Some((_, _, lines)) = &mut output {
            lines.push(line);
        }
        if line.starts_with("running ") && (line.ends_with(" tests") || line.ends_with(" test")) {
            current = if paired {
                binaries[block].clone()
            } else {
                "*".into()
            };
            block += 1;
            named = 0;
            continue;
        }
        if let Some(rest) = line.strip_prefix("test ")
            && let Some((name, outcome)) = rest.rsplit_once(" ... ")
        {
            let name = name.trim_end_matches(" - should panic");
            let outcome = outcome.trim();
            tally.known = true;
            match outcome {
                "ok" => {}
                "FAILED" => {
                    tally.failed.push(name.to_owned());
                    tally.failure(&current, name);
                }
                _ if outcome.starts_with("ignored") => {
                    tally.ignored += 1;
                    continue;
                }
                _ => continue,
            }
            tally.ran += 1;
            named += 1;
            if current.starts_with("doc:") {
                tally.doctests += 1;
            }
            tally
                .names
                .entry(current.clone())
                .or_default()
                .insert(name.to_owned());
        } else if line.starts_with("test result:") {
            tally.known = true;
            // `test result: ok. 3 passed; 0 failed; 1 ignored; ...`
            let count = |word| count_before(line, word).unwrap_or(0);
            let ran = count("passed") + count("failed");
            *tally.counts.entry(current.clone()).or_default() += ran + count("ignored");
            // Quiet output prints dots, not names: the summary is the count.
            if ran > named {
                tally.ran += ran - named;
                if current.starts_with("doc:") {
                    tally.doctests += ran - named;
                }
            }
            named = ran.max(named);
        } else if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" stdout ----"))
        {
            // A failure's captured output names it, in quiet output too.
            tally.push_failed(name);
            output = Some((current.clone(), name.to_owned(), Vec::new()));
        }
    }
    if let Some((target, name, lines)) = output {
        tally.failure(&target, &name).message = lines.join("\n").trim().to_owned();
    }
    tally
}

fn count_before(line: &str, word: &str) -> Option<usize> {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.iter().enumerate().find_map(|(at, current)| {
        if current.trim_end_matches([',', ';']) == word && at > 0 {
            words[at - 1].parse().ok()
        } else {
            None
        }
    })
}

fn count_before_any(line: &str, targets: &[&str]) -> Option<usize> {
    targets.iter().find_map(|word| count_before(line, word))
}

fn pytest_tally(stdout: &str) -> Tally {
    let mut tally = Tally::default();
    for raw in stdout.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let line = line.as_ref();
        let trimmed = line.trim_matches(['=', ' ']);
        if let Some(rest) = line
            .strip_prefix("ERROR: not found: ")
            .or_else(|| line.strip_prefix("ERROR: file or directory not found: "))
        {
            tally.not_found.push(rest.trim().to_owned());
        }
        // Short summary lines: `FAILED tests/test_a.py::test_b - assert 1 == 2`,
        // and with `-rA` also `PASSED` and `ERROR` lines.
        for (prefix, failing) in [("FAILED ", true), ("ERROR ", true), ("PASSED ", false)] {
            let Some(rest) = line.strip_prefix(prefix) else {
                continue;
            };
            let (name, message) = rest.split_once(" - ").unwrap_or((rest, ""));
            let name = name.trim();
            if prefix == "FAILED " {
                tally.failed.push(name.to_owned());
            }
            // `ERROR tests/test_a.py` reports a file that failed to collect.
            if prefix != "ERROR " || name.contains("::") {
                tally
                    .names
                    .entry(String::new())
                    .or_default()
                    .insert(name.to_owned());
            }
            if failing && name.contains("::") {
                tally.failure("", name).message = message.trim().to_owned();
            }
        }
        if trimmed.contains(" in ")
            && trimmed.starts_with(|c: char| c.is_ascii_digit())
            && [
                " passed",
                " failed",
                " error",
                " skipped",
                " deselected",
                " xfailed",
                " xpassed",
            ]
            .iter()
            .any(|w| trimmed.contains(w))
        {
            tally.known = true;
            let passed = count_before(trimmed, "passed").unwrap_or(0);
            let failed = count_before(trimmed, "failed").unwrap_or(0);
            let errors = count_before_any(trimmed, &["errors", "error"]).unwrap_or(0);
            let xfailed = count_before(trimmed, "xfailed").unwrap_or(0);
            let xpassed = count_before(trimmed, "xpassed").unwrap_or(0);
            tally.ignored = count_before(trimmed, "skipped").unwrap_or(0);
            tally.ran = passed + failed + errors + xfailed + xpassed;
        } else if trimmed.starts_with("no tests ran") {
            tally.known = true;
            tally.no_tests_matched = true;
        }
    }
    tally
}

fn js_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut failed_suites = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("No tests found")
            || trimmed.starts_with("No test files found")
            || trimmed.contains("No test files found, exiting")
        {
            tally.no_tests_matched = true;
        }
        // Jest: `Test Suites: 1 failed, 1 total`
        if let Some(rest) = trimmed.strip_prefix("Test Suites:") {
            failed_suites = failed_suites.max(count_before(rest, "failed").unwrap_or(0));
            if let Some(total) = count_before(rest, "total") {
                tally.files = Some(total);
            }
        }
        // Vitest: `Test Files  1 failed | 1 passed (2)`
        if let Some(total) = trimmed
            .strip_prefix("Test Files ")
            .and_then(|rest| rest.trim().rsplit_once('('))
            .and_then(|(_, total)| total.trim_end_matches(')').trim().parse::<usize>().ok())
        {
            tally.files = Some(total);
        }
        // Jest: `Tests:       1 failed, 6 passed, 7 total`
        if let Some(rest) = trimmed.strip_prefix("Tests:") {
            tally.known = true;
            tally.ran = count_before(rest, "total").unwrap_or(0);
            tally.ignored = count_before(rest, "skipped").unwrap_or(0);
            tally.ran = tally.ran.saturating_sub(tally.ignored);
        }
        // Vitest: `Tests  2 failed | 5 passed (7)` or `Tests  no tests`
        else if let Some(rest) = trimmed.strip_prefix("Tests ") {
            let rest = rest.trim();
            if rest == "no tests" {
                tally.known = true;
                tally.no_tests_matched = true;
            } else if let Some(total) = rest
                .rsplit_once('(')
                .and_then(|(_, total)| total.trim_end_matches(')').trim().parse::<usize>().ok())
            {
                tally.known = true;
                tally.ignored = count_before(rest, "skipped").unwrap_or(0);
                tally.ran = total.saturating_sub(tally.ignored);
            }
        }
        // Vitest: `Errors  1 error`
        else if let Some(rest) = trimmed.strip_prefix("Errors ")
            && let Some(count) = count_before_any(rest, &["error", "errors"])
        {
            tally.errors += count;
        }
        if let Some(file) = trimmed.strip_prefix("FAIL ").or_else(|| {
            trimmed
                .strip_prefix("❯ ")
                .filter(|rest| rest.contains(".test.") || rest.contains(".spec."))
        }) {
            let file = file.trim();
            tally.push_failed(file.split_whitespace().next().unwrap_or(file));
        }
    }
    if failed_suites > 0 && tally.ran == 0 {
        tally.errors += failed_suites;
    }
    tally.mark_empty_if_zero();
    tally
}

fn bun_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut current_file = String::new();
    let (mut pass_lines, mut fail_lines, mut skip_lines) = (0usize, 0usize, 0usize);
    let (mut summary_pass, mut summary_fail, mut summary_skip, mut summary_ran) = (0, 0, 0, 0);
    let mut saw_summary_counts = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "0 tests ran"
            || trimmed.starts_with("error: No tests found")
            || trimmed.starts_with("No tests found")
        {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Ran ")
            && rest.contains(" across ")
            && let Some(count) = count_before_any(rest, &["tests", "test"])
        {
            tally.known = true;
            summary_ran = count;
            // `Ran 3 tests across 2 files. [4.00ms]`
            tally.files = count_before_any(rest, &["files.", "file.", "files", "file"]);
            continue;
        }
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        if words.len() == 2
            && let Ok(count) = words[0].parse::<usize>()
        {
            let matched = match words[1] {
                "pass" => {
                    saw_summary_counts = true;
                    summary_pass = count;
                    true
                }
                "fail" => {
                    saw_summary_counts = true;
                    summary_fail = count;
                    true
                }
                "skip" | "todo" => {
                    summary_skip += count;
                    true
                }
                "error" | "errors" => {
                    tally.errors += count;
                    true
                }
                _ => false,
            };
            if matched {
                tally.known = true;
                continue;
            }
        }
        if let Some((rest, failed)) = trimmed
            .strip_prefix("(pass) ")
            .map(|r| (r, false))
            .or_else(|| trimmed.strip_prefix("(fail) ").map(|r| (r, true)))
        {
            tally.known = true;
            let name = strip_trailing_timing(rest.trim(), " [", ']');
            if failed {
                fail_lines += 1;
                let full = if !current_file.is_empty() && !name.contains(&current_file) {
                    format!("{current_file} › {name}")
                } else {
                    name.to_owned()
                };
                tally.push_failed(&full);
            } else {
                pass_lines += 1;
            }
            let key = if current_file.is_empty() {
                "*"
            } else {
                &current_file
            };
            tally
                .names
                .entry(key.to_owned())
                .or_default()
                .insert(name.to_owned());
            continue;
        }
        if trimmed.starts_with("(skip) ") || trimmed.starts_with("(todo) ") {
            tally.known = true;
            skip_lines += 1;
            continue;
        }
        if !line.starts_with(char::is_whitespace)
            && let Some(path) = trimmed.strip_suffix(':')
            && !path.contains(char::is_whitespace)
            && is_bun_test_file(path)
        {
            current_file = path.to_owned();
        }
    }
    let from_counts = if saw_summary_counts {
        summary_pass + summary_fail
    } else {
        summary_ran
    };
    tally.ran = from_counts.max(pass_lines + fail_lines);
    tally.ignored = summary_skip.max(skip_lines);
    tally.mark_empty_if_zero();
    tally
}

fn strip_trailing_timing<'a>(text: &'a str, open: &str, close: char) -> &'a str {
    if let Some((head, tail)) = text.rsplit_once(open)
        && let Some(inner) = tail.strip_suffix(close)
        && (inner.ends_with("ms") || inner.ends_with('s') || inner.ends_with('m'))
    {
        head.trim_end()
    } else {
        text
    }
}

fn node_test_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let (mut pass, mut fail, mut cancelled, mut skipped) = (0usize, 0usize, 0usize, 0usize);
    let mut total_tests: Option<usize> = None;
    let mut in_failing_section = false;
    let mut pending_tap_fail: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Could not find '") {
            tally.no_tests_matched = true;
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("# ")
            .or_else(|| trimmed.strip_prefix("ℹ "))
        {
            let mut parts = rest.split_whitespace();
            if let (Some(key), Some(val)) = (parts.next(), parts.next())
                && let Ok(num) = val.parse::<usize>()
            {
                let matched = match key {
                    "tests" => {
                        total_tests = Some(num);
                        true
                    }
                    "pass" => {
                        pass = num;
                        true
                    }
                    "fail" => {
                        fail = num;
                        true
                    }
                    "cancelled" => {
                        cancelled = num;
                        true
                    }
                    "skipped" | "todo" => {
                        skipped += num;
                        true
                    }
                    _ => false,
                };
                if matched {
                    tally.known = true;
                    continue;
                }
            }
        }
        if trimmed == "✖ failing tests:" {
            in_failing_section = true;
            continue;
        }
        if in_failing_section && let Some(rest) = trimmed.strip_prefix("✖ ") {
            tally.push_failed(strip_trailing_timing(rest.trim(), " (", ')'));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("not ok ") {
            if let Some(prev) = pending_tap_fail.take() {
                tally.push_failed(&prev);
            }
            if let Some((_, name)) = rest.split_once(" - ") {
                let name = name.trim();
                if !name.is_empty() {
                    pending_tap_fail = Some(name.to_owned());
                }
            }
            continue;
        }
        if trimmed.starts_with("failureType: 'subtestsFailed'")
            || trimmed.starts_with("failureType: \"subtestsFailed\"")
        {
            pending_tap_fail = None;
            continue;
        }
        if (trimmed.starts_with("ok ") || trimmed.starts_with("1.."))
            && let Some(prev) = pending_tap_fail.take()
        {
            tally.push_failed(&prev);
        }
    }
    if let Some(prev) = pending_tap_fail.take() {
        tally.push_failed(&prev);
    }
    tally.ran = pass + fail + cancelled;
    tally.ignored = skipped;
    if total_tests == Some(0) && tally.ran == 0 && tally.ignored == 0 && tally.failed.is_empty() {
        tally.no_tests_matched = true;
    }
    tally
}

fn playwright_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let (mut passed, mut failed, mut flaky, mut interrupted) = (0usize, 0usize, 0usize, 0usize);

    for line in text.lines() {
        let trimmed = line.trim();
        if matches!(
            trimmed.trim_end_matches('.'),
            "Error: No tests found" | "No tests found"
        ) {
            tally.no_tests_matched = true;
            continue;
        }
        if trimmed.contains("error was not a part of any test")
            || trimmed.contains("errors were not a part of any test")
        {
            let count = trimmed
                .split_whitespace()
                .next()
                .and_then(|word| word.parse::<usize>().ok())
                .unwrap_or(1);
            tally.errors += count;
            continue;
        }
        // Failure section header: `1) [chromium] › tests/auth.spec.ts:24:5 › Auth › rejects bad password ───`
        if let Some((num, rest)) = trimmed.split_once(") ")
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && rest.contains(" › ")
        {
            tally.push_failed(rest.trim_end_matches(['─', '-', ' ']).trim());
            continue;
        }
        // Totals lines: `37 passed (18.4s)`, `2 failed`, `1 flaky`, `3 skipped`, `1 interrupted`
        let mut parts = trimmed.split_whitespace();
        if let (Some(num), Some(word)) = (parts.next(), parts.next())
            && let Ok(count) = num.parse::<usize>()
        {
            let rest: Vec<&str> = parts.collect();
            let timing_only = rest.is_empty()
                || (rest.len() == 1 && rest[0].starts_with('(') && rest[0].ends_with(')'));
            if timing_only {
                let slot = match word {
                    "passed" => Some(&mut passed),
                    "failed" => Some(&mut failed),
                    "flaky" => Some(&mut flaky),
                    "skipped" => Some(&mut tally.ignored),
                    "interrupted" => Some(&mut interrupted),
                    _ => None,
                };
                if let Some(slot) = slot {
                    tally.known = true;
                    *slot = count;
                }
            }
        }
    }
    tally.ran = passed + failed + flaky + interrupted;
    tally.mark_empty_if_zero();
    tally
}

fn deno_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut in_errors_or_failures = false;
    let mut saw_error_line = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("No test modules found") {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        if trimmed == "ERRORS" || trimmed == "FAILURES" {
            in_errors_or_failures = true;
            continue;
        }
        // Summary line: `ok | 4 passed (2 steps) | 0 failed | 1 ignored (45ms)`
        // or `FAILED | 1 passed | 1 failed (12ms)`.
        if (trimmed.starts_with("ok |") || trimmed.starts_with("FAILED |"))
            && trimmed.contains("passed")
            && trimmed.contains("failed")
        {
            in_errors_or_failures = false;
            let passed = count_before(trimmed, "passed").unwrap_or(0);
            let failed = count_before(trimmed, "failed").unwrap_or(0);
            let ignored = count_before(trimmed, "ignored").unwrap_or(0);
            tally.known = true;
            tally.ran = passed + failed;
            tally.ignored = ignored;
            if passed == 0 && failed == 0 && ignored == 0 && tally.errors == 0 {
                tally.no_tests_matched = true;
            }
            continue;
        }
        if in_errors_or_failures
            && !line.starts_with([' ', '\t'])
            && let Some((name, loc)) = trimmed.split_once(" => ")
        {
            let name = name.trim();
            if !name.is_empty() && !loc.trim().is_empty() {
                tally.push_failed(name);
                continue;
            }
        }
        if trimmed.starts_with("error:") {
            saw_error_line = true;
        }
    }
    if saw_error_line && tally.ran == 0 && tally.failed.is_empty() && !tally.no_tests_matched {
        tally.errors += 1;
    }
    tally
}

fn dart_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let (mut passed, mut skipped, mut failed) = (0usize, 0usize, 0usize);

    for line in text.split(['\n', '\r']) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("No tests were found.")
            || trimmed.contains("No tests ran.")
            || trimmed.contains("No tests match")
        {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        if trimmed.starts_with("Failed to load ") {
            tally.errors += 1;
            continue;
        }
        // Standard `dart test` / `flutter test` progress & summary lines:
        // `00:02 +5 ~1 -1: Some tests failed.`
        // `00:01 +1 -1: test/calc_test.dart: computes tax [E]`
        let Some((header, body)) = trimmed.split_once(':') else {
            continue;
        };
        // Expect `MM:SS ...` so `header` is digits and `body` starts with `SS `.
        if header.is_empty() || !header.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some((counts_part, message)) = body.split_once(':') else {
            continue;
        };
        let mut tokens = counts_part.split_whitespace();
        let Some(secs) = tokens.next() else {
            continue;
        };
        if secs.is_empty() || !secs.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let mut saw_count = false;
        for tok in tokens {
            for (prefix, slot) in [('+', &mut passed), ('~', &mut skipped), ('-', &mut failed)] {
                if let Some(n) = tok.strip_prefix(prefix).and_then(|s| s.parse().ok()) {
                    *slot = n;
                    saw_count = true;
                    break;
                }
            }
        }
        if !saw_count {
            continue;
        }
        let msg = message.trim();
        if matches!(
            msg,
            "All tests passed!" | "Some tests failed." | "No tests ran."
        ) {
            tally.known = true;
        }
        if let Some(name) = msg.strip_suffix(" [E]") {
            let name = name.trim();
            if name.starts_with("loading ") {
                tally.errors += 1;
            } else {
                tally.push_failed(name);
            }
        }
    }
    if passed > 0 || failed > 0 || skipped > 0 {
        tally.known = true;
    }
    tally.ran = passed + failed;
    tally.ignored = skipped;
    if tally.known && tally.ran == 0 && tally.ignored == 0 && tally.errors == 0 && failed == 0 {
        tally.no_tests_matched = true;
    }
    tally
}

fn rspec_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut in_failed = false;
    let mut saw_failed_item = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "No examples found." {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        if trimmed == "Failed examples:" {
            in_failed = true;
            saw_failed_item = false;
            continue;
        }
        if in_failed {
            if let Some(rest) = trimmed.strip_prefix("rspec ") {
                saw_failed_item = true;
                let target = rest.split_whitespace().next().unwrap_or(rest);
                tally.push_failed(target.strip_prefix("./").unwrap_or(target));
                continue;
            } else if trimmed.is_empty() {
                if saw_failed_item {
                    in_failed = false;
                }
                continue;
            } else {
                in_failed = false;
            }
        }
        // `12 examples, 1 failure, 2 pending` or `0 examples, 0 failures, 1 error occurred outside of examples`
        if (trimmed.contains(" example,") || trimmed.contains(" examples,"))
            && (trimmed.contains(" failure") || trimmed.contains(" failures"))
            && let Some(examples) = count_before_any(trimmed, &["examples", "example"])
        {
            tally.known = true;
            let pending = count_before(trimmed, "pending").unwrap_or(0);
            tally.ignored = pending;
            tally.ran = examples.saturating_sub(pending);
            if trimmed.contains("outside of examples") {
                tally.errors += count_before_any(trimmed, &["errors", "error"]).unwrap_or(1);
            }
            if examples == 0 && tally.errors == 0 {
                tally.no_tests_matched = true;
            }
        }
    }
    tally
}

fn go_tally(stdout: &str) -> Tally {
    let mut tally = Tally::default();
    for raw in stdout.lines() {
        let clean = justless_core::view_util::strip_ansi_cow(raw);
        let line = clean.as_ref();
        let trimmed = line.trim();
        // `go test -json` emits one JSON event object per line.
        if trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && let Ok(event) = serde_json::from_str::<Value>(trimmed)
            && let Some(action) = event.get("Action").and_then(Value::as_str)
        {
            let test = event.get("Test").and_then(Value::as_str);
            match (action, test) {
                ("pass", Some(name)) => {
                    tally.known = true;
                    tally.ran += 1;
                    if !name.contains('/') {
                        tally
                            .names
                            .entry("*".into())
                            .or_default()
                            .insert(name.to_owned());
                    }
                }
                ("fail", Some(name)) => {
                    tally.known = true;
                    tally.ran += 1;
                    tally.push_failed(name);
                    if !name.contains('/') {
                        tally
                            .names
                            .entry("*".into())
                            .or_default()
                            .insert(name.to_owned());
                    }
                }
                ("skip", Some(name)) => {
                    tally.known = true;
                    tally.ignored += 1;
                    if !name.contains('/') {
                        tally
                            .names
                            .entry("*".into())
                            .or_default()
                            .insert(name.to_owned());
                    }
                }
                ("pass" | "fail", None) => {
                    tally.known = true;
                    tally.packages += 1;
                }
                ("output", None) => {
                    if let Some(out) = event.get("Output").and_then(Value::as_str) {
                        let out = out.trim();
                        if (out.starts_with("ok ") || out.starts_with("ok\t"))
                            && out.ends_with("(cached)")
                        {
                            tally.cached += 1;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if trimmed.starts_with("ok ") || trimmed.starts_with("ok\t") {
            tally.known = true;
            tally.packages += 1;
            if trimmed.ends_with("(cached)") {
                tally.cached += 1;
            }
        } else if trimmed.starts_with("FAIL\t") || trimmed.starts_with("FAIL ") {
            tally.known = true;
            tally.packages += 1;
        } else if let Some((rest, failed)) = trimmed
            .strip_prefix("--- FAIL: ")
            .map(|rest| (rest, true))
            .or_else(|| trimmed.strip_prefix("--- PASS: ").map(|rest| (rest, false)))
        {
            let name = rest.split_whitespace().next().unwrap_or(rest);
            if failed {
                tally.failed.push(name.to_owned());
            }
            tally.ran += 1;
            // Unindented results are top-level tests, the names `-run` selects.
            if line.starts_with("--- ") {
                tally
                    .names
                    .entry("*".into())
                    .or_default()
                    .insert(name.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("--- SKIP: ") {
            tally.ignored += 1;
            if line.starts_with("--- ") {
                tally.known = true;
                let name = rest.split_whitespace().next().unwrap_or(rest);
                tally
                    .names
                    .entry("*".into())
                    .or_default()
                    .insert(name.to_owned());
            }
        }
    }
    tally
}

/// The numbers after each `label:` in a summary line such as Surefire's
/// `Tests run: 3, Failures: 0, Errors: 0, Skipped: 1`.
fn labeled_counts(line: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for part in line.split([',', '.', '-', '|']) {
        if let Some((label, value)) = part.split_once(':') {
            let digits: String = value
                .trim()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(count) = digits.parse() {
                counts.insert(label.trim().to_ascii_lowercase(), count);
            }
        }
    }
    counts
}

/// How a failure reads when the output counted it without a name.
const UNNAMED: &str = "unnamed failure #";

/// Adds unnamed failures until the tally holds as many as a summary counted.
fn count_failures(tally: &mut Tally, count: usize) {
    for at in tally.failed.len()..count {
        tally.failed.push(format!("{UNNAMED}{}", at + 1));
    }
}

/// A test name, once per name, under the `*` key that says which classes ran.
fn ran_class(tally: &mut Tally, class: &str) {
    if !class.is_empty() {
        tally
            .names
            .entry("*".into())
            .or_default()
            .insert(class.to_owned());
    }
}

/// `dotnet test`: VSTest's `Passed!`/`Failed!` line per assembly, the older
/// `Total tests:` block, or Microsoft.Testing.Platform's run summary.
/// `Passed`/`Failed` lines name tests when the logger prints them.
fn dotnet_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let (mut summaries, mut ran, mut ignored, mut failures) = (0, 0, 0, 0);
    let mut legacy: Option<BTreeMap<String, usize>> = None;
    let mut platform: Option<BTreeMap<String, usize>> = None;
    let mut no_match = false;
    // Result lines that named their class.
    let mut classified = 0;
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        if (trimmed.starts_with("Passed!")
            || trimmed.starts_with("Failed!")
            || trimmed.starts_with("Skipped!"))
            && trimmed.contains("Total:")
        {
            let counts = labeled_counts(trimmed);
            summaries += 1;
            let failed = counts.get("failed").copied().unwrap_or(0);
            ran += counts.get("passed").copied().unwrap_or(0) + failed;
            ignored += counts.get("skipped").copied().unwrap_or(0);
            failures += failed;
        } else if let Some(rest) = trimmed.strip_prefix("Total tests:") {
            let block = legacy.get_or_insert_with(BTreeMap::new);
            block.extend(labeled_counts(&format!("total: {rest}")));
        } else if trimmed.starts_with("Test run summary:") {
            platform = Some(BTreeMap::new());
        } else if let Some(block) = platform.as_mut().or(legacy.as_mut())
            && let Some((label, value)) = trimmed.split_once(':')
            && matches!(
                label.trim().to_ascii_lowercase().as_str(),
                "passed" | "failed" | "skipped" | "succeeded" | "total" | "error"
            )
            && let Ok(count) = value.split_whitespace().next().unwrap_or("").parse()
        {
            block.insert(label.trim().to_ascii_lowercase(), count);
        }
        if trimmed.starts_with("No test matches the given testcase filter")
            || trimmed.starts_with("No test is available in")
            || trimmed.contains("Zero tests ran")
        {
            no_match = true;
        }
        // `  Failed Acme.Tests.CalcTests.Adds [12 ms]`
        for (prefix, failing) in [("Failed ", true), ("Passed ", false), ("Skipped ", false)] {
            if let Some(rest) = trimmed.strip_prefix(prefix)
                && trimmed.ends_with(']')
                && let Some((name, _)) = rest.rsplit_once(" [")
            {
                let name = name.trim();
                if failing {
                    tally.push_failed(name);
                }
                // `Ns.Class.Method(args)`: the class is before the method.
                let plain = name.split('(').next().unwrap_or(name);
                if let Some((class, _)) = plain.rsplit_once('.') {
                    ran_class(&mut tally, class);
                    classified += 1;
                }
            }
        }
        if trimmed.contains("Build FAILED") || trimmed.contains(": error CS") {
            tally.errors += 1;
        }
    }
    if summaries > 0 {
        tally.known = true;
        tally.ran = ran;
        tally.ignored = ignored;
        count_failures(&mut tally, failures);
    } else if let Some(block) = platform.or(legacy) {
        let total = block.get("total").copied().unwrap_or(0);
        let skipped = block.get("skipped").copied().unwrap_or(0);
        let failed = block.get("failed").copied().unwrap_or(0);
        tally.known = block.contains_key("total");
        tally.ran = total.saturating_sub(skipped);
        tally.ignored = skipped;
        count_failures(&mut tally, failed);
    }
    if no_match && tally.ran == 0 && tally.failed.is_empty() {
        tally.known = true;
        tally.no_tests_matched = true;
    }
    // The console logger lists passing tests only above its default
    // verbosity, and frameworks other than xUnit name a test by its method
    // alone. Classes from a partial list cannot show what did not run.
    if classified < tally.ran + tally.ignored {
        tally.names.remove("*");
    }
    tally.mark_empty_if_zero();
    tally
}

/// Maven Surefire: `Tests run:` per class (`… in com.acme.TaxTest`) and in
/// the `Results:` summary, `Running` lines that name each class, and the
/// messages for a run that matched no test.
fn maven_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut classes = (0, 0, 0, false);
    let mut summary = (0, 0, 0, false);
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let mut body = line.trim();
        for level in ["[INFO]", "[ERROR]", "[WARNING]", "[WARN]", "[DEBUG]"] {
            if let Some(rest) = body.strip_prefix(level) {
                body = rest.trim();
                break;
            }
        }
        if let Some(class) = body.strip_prefix("Running ") {
            ran_class(&mut tally, class.split_whitespace().next().unwrap_or(class));
        }
        if body.starts_with("Tests run:") {
            let counts = labeled_counts(body);
            let run = counts.get("tests run").copied().unwrap_or(0);
            let skipped = counts.get("skipped").copied().unwrap_or(0);
            let failed = counts.get("failures").copied().unwrap_or(0)
                + counts.get("errors").copied().unwrap_or(0);
            let target = if body.contains("Time elapsed") {
                // `… -- in com.acme.TaxTest` (3.x) or `… - in com.acme.TaxTest` (2.x).
                if let Some((_, class)) = body.rsplit_once(" in ") {
                    ran_class(&mut tally, class.trim());
                }
                &mut classes
            } else {
                &mut summary
            };
            target.0 += run - skipped.min(run);
            target.1 += skipped;
            target.2 += failed;
            target.3 = true;
        } else if (body.contains("<<< FAILURE!") || body.contains("<<< ERROR!"))
            && !body.contains("Tests run:")
        {
            // `com.acme.TaxTest.adds -- Time elapsed: …` (3.x) or
            // `adds(com.acme.TaxTest)  Time elapsed: …` (2.x).
            let name = body
                .split(" -- ")
                .next()
                .unwrap_or(body)
                .split("  Time elapsed")
                .next()
                .unwrap_or(body)
                .trim();
            tally.push_failed(name);
        }
        if body.contains("No tests matching pattern")
            || body.contains("No tests were executed")
            || body == "No tests to run."
        {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        if body.contains("COMPILATION ERROR") {
            tally.errors += 1;
        }
    }
    let (ran, ignored, failed, seen) = if summary.3 { summary } else { classes };
    if seen {
        tally.known = true;
        tally.ran = ran;
        tally.ignored = ignored;
        count_failures(&mut tally, failed);
    }
    tally.mark_empty_if_zero();
    tally
}

/// Gradle: `N tests completed, M failed`, test events such as
/// `com.acme.TaxTest > adds() FAILED`, and the failure for filters that
/// matched nothing. Gradle prints no count when every test passes; the
/// JUnit XML reports supply it.
fn gradle_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut summary = None;
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        if trimmed.contains("No tests found for given includes") {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        // `3 tests completed, 1 failed, 1 skipped`
        if trimmed.contains(" completed")
            && let Some(total) = count_before_any(trimmed, &["tests", "test"])
        {
            let failures = count_before(trimmed, "failed").unwrap_or(0);
            let skips = count_before(trimmed, "skipped").unwrap_or(0);
            summary = Some((total, failures, skips));
        }
        if let Some((class, rest)) = trimmed.split_once(" > ") {
            let outcome = rest.rsplit(' ').next().unwrap_or("");
            if matches!(outcome, "PASSED" | "FAILED" | "SKIPPED") && !class.contains(' ') {
                ran_class(&mut tally, class);
                match outcome {
                    "PASSED" => passed += 1,
                    "FAILED" => {
                        failed += 1;
                        let test = rest.trim_end_matches("FAILED").trim();
                        tally.push_failed(&format!("{class}.{test}"));
                    }
                    _ => skipped += 1,
                }
            }
        }
        if trimmed.starts_with("Execution failed for task")
            && (trimmed.contains("compile") || trimmed.contains("Compile"))
        {
            tally.errors += 1;
        }
    }
    if let Some((total, failures, skips)) = summary {
        tally.known = true;
        tally.ran = total.saturating_sub(skips);
        tally.ignored = skips;
        count_failures(&mut tally, failures);
    } else if passed + failed + skipped > 0 {
        tally.known = true;
        tally.ran = passed + failed;
        tally.ignored = skipped;
    }
    tally
}

/// PHPUnit: `OK (3 tests, 5 assertions)`, the `Tests: 3, Assertions: 5, …`
/// line after failures or issues, `No tests executed!`, and the numbered
/// failures such as `1) Acme\Tests\MoneyTest::testAdd`.
fn phpunit_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut listing = false;
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        if trimmed.starts_with("There was ") || trimmed.starts_with("There were ") {
            listing = trimmed.contains("failure") || trimmed.contains("error");
            continue;
        }
        if listing
            && let Some((number, name)) = trimmed.split_once(") ")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            tally.push_failed(name.trim());
        }
        if let Some(rest) = trimmed.strip_prefix("OK (")
            && let Some(tests) = count_before_any(rest, &["tests", "test"])
        {
            tally.known = true;
            tally.ran = tests;
        } else if trimmed.starts_with("Tests: ") && trimmed.contains("Assertions:") {
            let counts = labeled_counts(trimmed);
            let tests = counts.get("tests").copied().unwrap_or(0);
            let skipped = counts.get("skipped").copied().unwrap_or(0)
                + counts.get("incomplete").copied().unwrap_or(0);
            let failures = counts.get("failures").copied().unwrap_or(0)
                + counts.get("errors").copied().unwrap_or(0);
            tally.known = true;
            tally.ran = tests.saturating_sub(skipped);
            tally.ignored = skipped;
            count_failures(&mut tally, failures);
        }
        if trimmed.starts_with("No tests executed!") {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        if trimmed.starts_with("PHP Parse error") || trimmed.starts_with("PHP Fatal error") {
            tally.errors += 1;
        }
    }
    tally.mark_empty_if_zero();
    tally
}

/// ExUnit through `mix test`: `1 doctest, 3 tests, 1 failure, 2 excluded`
/// (Elixir 1.19 puts `(2 excluded)` last and leaves them out of the count;
/// 1.20 prints `Result: 3/4 passed` and `Failed: 1 test`), the messages for
/// paths or filters that matched nothing, and numbered failures such as
/// `1) test adds (CalcTest)`.
fn mix_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut failed_line = 0;
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        let summary = trimmed.starts_with(|c: char| c.is_ascii_digit())
            && trimmed.contains(" failure")
            && (trimmed.contains(" test") || trimmed.contains(" doctest"));
        // Before 1.19 a run of no test prints `0 failures` alone.
        if trimmed == "0 failures" || trimmed.starts_with("0 failures,") {
            tally.known = true;
            tally.ran = 0;
        } else if let Some(rest) = trimmed.strip_prefix("Result: ") {
            // `Result: 3 passed`, `Result: 447/455 passed (…)`, `Result: 0 tests`,
            // each followed by `, N invalid`, `, N skipped` or `, N excluded`.
            let head = rest.split([',', '(']).next().unwrap_or_default();
            let total = match head.split_whitespace().collect::<Vec<_>>().as_slice() {
                [count, "passed"] => count
                    .split_once('/')
                    .map_or(*count, |(_, total)| total)
                    .parse::<usize>()
                    .ok(),
                ["0", "tests" | "test"] => Some(0),
                _ => None,
            };
            if let Some(total) = total {
                tally.known = true;
                tally.ran = total;
                tally.ignored = count_before(rest, "skipped").unwrap_or(0);
                tally.errors += count_before(rest, "invalid").unwrap_or(0);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Failed: ") {
            // `Failed: 8 tests, 1 property`
            failed_line += rest
                .split(',')
                .filter_map(|part| part.split_whitespace().next()?.parse::<usize>().ok())
                .sum::<usize>();
        }
        if summary {
            let tests = count_before_any(trimmed, &["tests", "test"]).unwrap_or(0);
            let doctests = count_before_any(trimmed, &["doctests", "doctest"]).unwrap_or(0);
            let excluded = count_before(trimmed, "excluded").unwrap_or(0);
            let skipped = count_before(trimmed, "skipped").unwrap_or(0);
            let invalid = count_before(trimmed, "invalid").unwrap_or(0);
            let failures = count_before_any(trimmed, &["failures", "failure"]).unwrap_or(0);
            tally.known = true;
            tally.doctests = doctests;
            tally.ran = (tests + doctests).saturating_sub(excluded + skipped);
            tally.ignored = skipped;
            tally.errors += invalid;
            count_failures(&mut tally, failures);
        } else if let Some((number, rest)) = trimmed.split_once(") test ")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            tally.push_failed(rest.trim());
        }
        if trimmed.starts_with("There are no tests to run")
            || trimmed.starts_with("Paths given to `mix test` did not match")
            || trimmed.starts_with("Paths given to \"mix test\" did not match")
        {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        if trimmed.starts_with("== Compilation error") || trimmed.starts_with("** (CompileError)") {
            tally.errors += 1;
        }
    }
    count_failures(&mut tally, failed_line);
    tally.mark_empty_if_zero();
    tally
}

/// `swift test`: XCTest's outermost `Executed N tests, with M failures`,
/// which closes its run, and Swift Testing's `Test run with N tests`.
fn swift_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut xctest = None;
    let mut testing: Option<(usize, usize)> = None;
    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        // Nested suites print their own line; the last one is the whole run.
        if let Some(rest) = trimmed.strip_prefix("Executed ")
            && let Some(tests) = count_before_any(rest, &["tests", "test"])
        {
            // `Executed 5 tests, with 1 test skipped and 0 failures (0 unexpected)`
            let skipped = rest
                .split_once(" skipped")
                .and_then(|(head, _)| head.split_whitespace().rev().nth(1)?.parse().ok())
                .unwrap_or(0);
            let failures = count_before_any(rest, &["failures", "failure"]).unwrap_or(0);
            xctest = Some((tests, skipped, failures));
        }
        // `✔ Test run with 3 tests in 1 suite passed after 0.001 seconds.`
        if let Some(at) = trimmed.find("Test run with ") {
            let rest = &trimmed[at + "Test run with ".len()..];
            if let Some(tests) = rest.split_whitespace().next().and_then(|n| n.parse().ok()) {
                let issues = if rest.contains(" failed ") {
                    count_before_any(rest.trim_end_matches('.'), &["issues", "issue"]).unwrap_or(1)
                } else {
                    0
                };
                testing = Some((tests, issues));
            }
        }
        if let Some(rest) = trimmed.strip_prefix("Test Case '")
            && let Some((name, outcome)) = rest.split_once("' ")
            && outcome.starts_with("failed")
        {
            tally.push_failed(name);
        }
        // `✘ Test "halves" failed after …`, but not the run's own summary.
        if trimmed.starts_with("✘ Test ")
            && !trimmed.starts_with("✘ Test run with ")
            && let Some((name, _)) = trimmed["✘ Test ".len()..].split_once(" failed after")
        {
            tally.push_failed(name.trim_matches('"'));
        }
        // `warning: No matching test cases were run`
        if trimmed.contains("No matching test cases were run") {
            tally.known = true;
            tally.no_tests_matched = true;
        }
        if trimmed.starts_with("error: ") && !trimmed.contains("XCT") {
            tally.errors += 1;
        }
    }
    let mut counted = 0;
    if let Some((tests, skipped, failures)) = xctest {
        tally.known = true;
        tally.ran += tests.saturating_sub(skipped);
        tally.ignored += skipped;
        counted += failures;
    }
    if let Some((tests, issues)) = testing {
        tally.known = true;
        tally.ran += tests;
        if issues > 0 {
            counted = counted.max(tally.failed.len()).max(1);
        }
    }
    count_failures(&mut tally, counted);
    tally.mark_empty_if_zero();
    tally
}

fn mocha_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let (mut passed, mut failed, mut pending) = (0usize, 0usize, 0usize);
    let mut saw_failing_summary = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("No test files found") {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        // Mocha summary lines: `4 passing (12ms)`, `1 pending`, `2 failing`.
        let mut parts = trimmed.split_whitespace();
        if let (Some(num), Some(word)) = (parts.next(), parts.next())
            && let Ok(count) = num.parse::<usize>()
        {
            let rest: Vec<&str> = parts.collect();
            let timing_only = rest.is_empty()
                || (rest.len() == 1 && rest[0].starts_with('(') && rest[0].ends_with(')'));
            if timing_only {
                match word {
                    "passing" => {
                        tally.known = true;
                        passed = count;
                        continue;
                    }
                    "failing" => {
                        tally.known = true;
                        failed = count;
                        saw_failing_summary = true;
                        continue;
                    }
                    "pending" => {
                        tally.known = true;
                        pending = count;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        // Failure heading after `N failing`: `1) Calculator adds numbers:`
        if saw_failing_summary
            && let Some((num, rest)) = trimmed.split_once(") ")
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            let title = rest.trim().trim_end_matches(':').trim();
            if !title.is_empty() {
                tally.push_failed(title);
            }
        }
    }
    tally.ran = passed + failed;
    tally.ignored = pending;
    count_failures(&mut tally, failed);
    tally.mark_empty_if_zero();
    tally
}

fn minitest_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut expect_failure_header = false;
    let mut failure_count = 0usize;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "Failure:" || trimmed == "Error:" {
            expect_failure_header = true;
            continue;
        }
        if expect_failure_header {
            expect_failure_header = false;
            let header = trimmed
                .split_once(" [")
                .map_or(trimmed.trim_end_matches(':'), |(name, _)| name)
                .trim();
            if !header.is_empty() {
                tally.push_failed(header);
            }
            continue;
        }
        // Rails rerun hint: `rails test test/models/order_test.rb:5`
        if let Some(rest) = trimmed
            .strip_prefix("rails test ")
            .or_else(|| trimmed.strip_prefix("bin/rails test "))
        {
            let target = rest.split_whitespace().next().unwrap_or(rest).trim();
            if target.contains("_test.rb") {
                tally.push_failed(target);
            }
            continue;
        }
        // Summary: `3 runs, 5 assertions, 1 failures, 0 errors, 1 skips`
        if (trimmed.contains(" runs,") || trimmed.contains(" run,"))
            && (trimmed.contains(" assertions,") || trimmed.contains(" assertion,"))
            && (trimmed.contains(" failures,") || trimmed.contains(" failure,"))
            && let Some(runs) = count_before_any(trimmed, &["runs", "run"])
        {
            let failures = count_before_any(trimmed, &["failures", "failure"]).unwrap_or(0);
            let errors = count_before_any(trimmed, &["errors", "error"]).unwrap_or(0);
            let skips = count_before_any(trimmed, &["skips", "skip"]).unwrap_or(0);
            tally.known = true;
            tally.ignored = skips;
            tally.ran = runs.saturating_sub(skips);
            failure_count = failures + errors;
            if runs == 0 && errors > 0 {
                tally.errors += errors;
            }
        }
    }
    count_failures(&mut tally, failure_count);
    tally.mark_empty_if_zero();
    tally
}

fn zig_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut saw_compile_error = false;
    let mut failed_count = 0usize;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // `All 3 tests passed.` / `All 0 tests passed.`
        if let Some(rest) = trimmed.strip_prefix("All ")
            && let Some(count) = count_before_any(rest, &["tests", "test"])
            && rest.contains("passed")
        {
            tally.known = true;
            tally.ran = count;
            continue;
        }
        // `1 passed; 0 skipped; 1 failed.`
        if trimmed.contains("passed;") && trimmed.contains("skipped;") && trimmed.contains("failed")
        {
            let passed = count_before(trimmed, "passed").unwrap_or(0);
            let skipped = count_before(trimmed, "skipped").unwrap_or(0);
            let failed = count_before_any(trimmed.trim_end_matches('.'), &["failed"]).unwrap_or(0);
            tally.known = true;
            tally.ran = passed + failed;
            tally.ignored = skipped;
            failed_count = failed;
            continue;
        }
        // Failure lines:
        // `1/3 billing.test.adds tax...FAIL (TestExpectedEqual)`
        // `Test [1/3] billing.test.adds tax... FAIL (TestExpectedEqual)`
        if let Some((before_fail, _)) = trimmed
            .split_once("...FAIL")
            .or_else(|| trimmed.split_once("... FAIL"))
        {
            let name = before_fail
                .strip_prefix("Test ")
                .unwrap_or(before_fail)
                .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '[' | ']' | '/'))
                .trim();
            if !name.is_empty() {
                tally.push_failed(name);
            }
            continue;
        }
        if trimmed.contains(": error:") {
            saw_compile_error = true;
        }
    }
    if saw_compile_error && !tally.known && tally.failed.is_empty() {
        tally.errors += 1;
    }
    count_failures(&mut tally, failed_count);
    tally.mark_empty_if_zero();
    tally
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BazelOutcome {
    Passed { cached: bool },
    Flaky,
    Skipped,
    Failed,
    Timeout,
    Incomplete,
    BuildFailed,
    NoStatus,
}

impl BazelOutcome {
    fn rank(self) -> u8 {
        match self {
            Self::BuildFailed => 5,
            Self::NoStatus => 4,
            Self::Failed | Self::Timeout | Self::Incomplete => 3,
            Self::Flaky => 2,
            Self::Passed { .. } => 1,
            Self::Skipped => 0,
        }
    }
}

fn bazel_status_boundary(rest: &str, keyword: &str) -> bool {
    rest.strip_prefix(keyword).is_some_and(|after| {
        after.is_empty()
            || after.starts_with(char::is_whitespace)
            || after.starts_with([',', '(', ':'])
    })
}

fn parse_bazel_target_line(trimmed: &str) -> Option<(&str, BazelOutcome)> {
    if !(trimmed.starts_with("//") || trimmed.starts_with('@')) {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let target = parts.next()?;
    if !target.contains("//") {
        return None;
    }
    let mut rest = parts.next()?.trim_start();
    if let Some(after_shard) = rest.strip_prefix("(shard ") {
        let close = after_shard.find(')')?;
        rest = after_shard[close + 1..].trim_start();
    }
    let cached = if let Some(after_cached) = rest.strip_prefix("(cached)")
        && (after_cached.is_empty() || after_cached.starts_with(char::is_whitespace))
    {
        rest = after_cached.trim_start();
        true
    } else {
        false
    };
    let outcome = if bazel_status_boundary(rest, "FAILED TO BUILD") {
        BazelOutcome::BuildFailed
    } else if bazel_status_boundary(rest, "NO STATUS") {
        BazelOutcome::NoStatus
    } else if bazel_status_boundary(rest, "PASSED") {
        BazelOutcome::Passed { cached }
    } else if bazel_status_boundary(rest, "FAILED") {
        BazelOutcome::Failed
    } else if bazel_status_boundary(rest, "TIMEOUT") {
        BazelOutcome::Timeout
    } else if bazel_status_boundary(rest, "FLAKY") {
        BazelOutcome::Flaky
    } else if bazel_status_boundary(rest, "INCOMPLETE") {
        BazelOutcome::Incomplete
    } else if bazel_status_boundary(rest, "SKIPPED") {
        BazelOutcome::Skipped
    } else {
        return None;
    };
    Some((target, outcome))
}

fn parse_bazel_stream_line(trimmed: &str) -> Option<(&str, BazelOutcome)> {
    let (rest, outcome) = if let Some(r) = trimmed.strip_prefix("FAIL:") {
        (r, BazelOutcome::Failed)
    } else if let Some(r) = trimmed.strip_prefix("TIMEOUT:") {
        (r, BazelOutcome::Timeout)
    } else if let Some(r) = trimmed.strip_prefix("FLAKY:") {
        (r, BazelOutcome::Flaky)
    } else if let Some(r) = trimmed.strip_prefix("PASS:") {
        (r, BazelOutcome::Passed { cached: false })
    } else {
        return None;
    };
    let target = rest.split_whitespace().next()?;
    ((target.starts_with("//") || target.starts_with('@')) && target.contains("//"))
        .then_some((target, outcome))
}

/// Parses `bazel test` / `bazelisk test` output:
/// - Summary table lines (`//pkg:target [(cached)] PASSED|FAILED|TIMEOUT|FLAKY|FAILED TO BUILD|SKIPPED|INCOMPLETE|NO STATUS`),
/// - Streaming lines (`FAIL: //pkg:target ...`, `TIMEOUT: ...`, `FLAKY: ...`, `PASS: ...`),
/// - Final summary line (`Executed N out of M tests: ...`),
/// - Build error and zero-test-target diagnostics.
fn bazel_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut summary_targets = BTreeMap::<String, BazelOutcome>::new();
    let mut stream_targets = BTreeMap::<String, BazelOutcome>::new();
    let mut saw_executed = false;
    let mut executed_out_of = 0usize;
    let (mut exec_passed, mut exec_failed, mut exec_flaky, mut exec_skipped, mut exec_build_failed) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut build_completed_failed = 0usize;
    let mut saw_no_targets = false;
    let mut saw_build_error = false;

    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("No test targets were found") {
            saw_no_targets = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("INFO: Build completed, ")
            && rest.contains("FAILED")
            && let Some(count) = count_before_any(rest, &["tests", "test"])
        {
            tally.known = true;
            build_completed_failed = build_completed_failed.max(count);
            continue;
        }
        if trimmed.starts_with("ERROR: Build did NOT complete successfully")
            || trimmed.starts_with("FAILED: Build did NOT complete successfully")
            || trimmed.starts_with("ERROR: Analysis of target ")
            || (trimmed.starts_with("ERROR: ") && trimmed.contains(" failed: (Exit "))
        {
            saw_build_error = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Executed ")
            && let Some((left, detail)) = rest.split_once(" out of ")
            && left.trim().parse::<usize>().is_ok()
            && let Some((out_of_part, clauses)) = detail.split_once(':')
            && let Some(out_of) = out_of_part
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<usize>().ok())
            && (out_of_part.contains(" test") || out_of_part.contains(" tests"))
        {
            saw_executed = true;
            executed_out_of = out_of;
            for part in clauses.split([',', ';', '.']) {
                for clause in part.split(" and ") {
                    let clause = clause.trim();
                    let mut words = clause.split_whitespace();
                    let Some(num) = words.next().and_then(|w| w.parse::<usize>().ok()) else {
                        continue;
                    };
                    let tail = words.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
                    if tail.contains("to build") || tail.contains("not build") {
                        exec_build_failed += num;
                    } else if tail.contains("flaky") {
                        exec_flaky += num;
                    } else if tail.contains("skipped") {
                        exec_skipped += num;
                    } else if tail.contains("pass") {
                        exec_passed += num;
                    } else if tail.contains("fail")
                        || tail.contains("incomplete")
                        || tail.contains("timeout")
                        || tail.contains("timed out")
                    {
                        exec_failed += num;
                    }
                }
            }
            continue;
        }
        if let Some((target, outcome)) = parse_bazel_target_line(trimmed) {
            summary_targets
                .entry(target.to_owned())
                .and_modify(|existing| {
                    if outcome.rank() > existing.rank() {
                        *existing = outcome;
                    }
                })
                .or_insert(outcome);
            continue;
        }
        if let Some((target, outcome)) = parse_bazel_stream_line(trimmed) {
            stream_targets
                .entry(target.to_owned())
                .and_modify(|existing| {
                    if outcome.rank() > existing.rank() {
                        *existing = outcome;
                    }
                })
                .or_insert(outcome);
        }
    }

    for (target, outcome) in stream_targets {
        summary_targets.entry(target).or_insert(outcome);
    }

    let (mut t_passed, mut t_cached, mut t_flaky, mut t_failed, mut t_build_failed, mut t_skipped) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for (target, outcome) in &summary_targets {
        match *outcome {
            BazelOutcome::Passed { cached } => {
                t_passed += 1;
                if cached {
                    t_cached += 1;
                }
                tally
                    .names
                    .entry("*".into())
                    .or_default()
                    .insert(target.clone());
            }
            BazelOutcome::Flaky => {
                t_flaky += 1;
                tally
                    .names
                    .entry("*".into())
                    .or_default()
                    .insert(target.clone());
            }
            BazelOutcome::Skipped => {
                t_skipped += 1;
            }
            BazelOutcome::Failed | BazelOutcome::Timeout | BazelOutcome::Incomplete => {
                t_failed += 1;
                tally.push_failed(target);
                tally
                    .names
                    .entry("*".into())
                    .or_default()
                    .insert(target.clone());
            }
            BazelOutcome::BuildFailed | BazelOutcome::NoStatus => {
                t_build_failed += 1;
                tally.push_failed(target);
            }
        }
    }

    let build_failures = t_build_failed.max(exec_build_failed);
    let test_failures = t_failed.max(exec_failed).max(build_completed_failed);
    tally.cached = t_cached;
    tally.errors = build_failures;
    if saw_build_error && tally.errors == 0 && tally.failed.is_empty() {
        tally.errors += 1;
    }
    tally.ignored = t_skipped.max(exec_skipped);
    tally.ran = (t_passed + t_flaky + t_failed).max(exec_passed + exec_flaky + exec_failed);
    tally.known |= saw_executed || !summary_targets.is_empty() || saw_no_targets;
    count_failures(&mut tally, test_failures + build_failures);
    tally.files = if saw_executed {
        Some(executed_out_of.max(summary_targets.len()))
    } else if !summary_targets.is_empty() {
        Some(summary_targets.len())
    } else if saw_no_targets {
        Some(0)
    } else {
        None
    };
    if (saw_no_targets || (saw_executed && executed_out_of == 0))
        && tally.ran == 0
        && tally.ignored == 0
        && tally.errors == 0
        && tally.failed.is_empty()
    {
        tally.no_tests_matched = true;
    }
    tally.mark_empty_if_zero();
    tally
}

/// Where Maven, Gradle and sbt write JUnit XML reports, below the project.
pub fn report_dir(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Maven => Some("target/surefire-reports"),
        Kind::Gradle => Some("build/test-results/test"),
        Kind::Sbt => Some("target/test-reports"),
        _ => None,
    }
}

fn is_scala_suite_header(body: &str) -> Option<&str> {
    let name = body.strip_suffix(':')?;
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    if matches!(
        name,
        "Passed"
            | "Failed"
            | "Total"
            | "Suites"
            | "Tests"
            | "Error"
            | "Errors"
            | "Warning"
            | "Info"
            | "Success"
            | "Debug"
            | "Project"
            | "ScalaTest"
    ) {
        return None;
    }
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
    };
    let last = name.rsplit('.').next()?;
    let starts_upper = last.chars().next().is_some_and(|c| c.is_ascii_uppercase());
    (starts_upper && name.split('.').all(valid_part)).then_some(name)
}

/// `sbt test` / `sbt "testOnly ..."`: parses sbt's own `Passed:` / `Failed:`
/// summary lines, `No tests to run for ...`, `[error] Failed tests:`,
/// ScalaTest/MUnit/JUnit suite lines, and compilation errors.
fn sbt_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut in_failed_tests = false;
    let mut summary_ran = 0usize;
    let mut summary_failed = 0usize;
    let mut summary_ignored = 0usize;
    let mut saw_sbt_summary = false;
    let mut scalatest_summary: Option<(usize, usize, usize)> = None;
    let mut saw_test_activity = false;
    let mut suite_headers = Vec::<String>::new();

    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        let (is_error, body) = if let Some(rest) = trimmed.strip_prefix("[error]") {
            (true, rest.trim())
        } else if let Some(rest) = trimmed
            .strip_prefix("[info]")
            .or_else(|| trimmed.strip_prefix("[warn]"))
            .or_else(|| trimmed.strip_prefix("[success]"))
            .or_else(|| trimmed.strip_prefix("[debug]"))
        {
            (false, rest.trim())
        } else {
            (false, trimmed)
        };
        if body.is_empty() {
            in_failed_tests = false;
            continue;
        }
        if in_failed_tests {
            if is_error
                && !body.contains(char::is_whitespace)
                && !body.starts_with('(')
                && body
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'))
            {
                tally.push_failed(body);
                ran_class(&mut tally, body);
                continue;
            }
            in_failed_tests = false;
        }
        if body == "Failed tests:" {
            in_failed_tests = true;
            tally.known = true;
            continue;
        }
        if body.starts_with("No tests to run for ") || body == "No tests to run." {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        // `[info] Passed: Total 4, Failed 0, Errors 0, Passed 4`
        // `[error] Failed: Total 4, Failed 1, Errors 0, Passed 3`
        if let Some(rest) = body
            .strip_prefix("Passed: ")
            .or_else(|| body.strip_prefix("Failed: "))
            && rest.contains("Total ")
            && rest.contains("Failed ")
            && rest.contains("Passed ")
        {
            let mut total = 0usize;
            let mut failed = 0usize;
            let mut errors = 0usize;
            let mut passed = 0usize;
            let mut skipped = 0usize;
            for part in rest.split(',') {
                let mut words = part.split_whitespace();
                let (Some(label), Some(num)) = (words.next(), words.next()) else {
                    continue;
                };
                let Ok(count) = num.parse::<usize>() else {
                    continue;
                };
                match label.to_ascii_lowercase().as_str() {
                    "total" => total = count,
                    "failed" => failed = count,
                    "errors" => errors = count,
                    "passed" => passed = count,
                    "skipped" | "ignored" | "pending" | "canceled" => skipped += count,
                    _ => {}
                }
            }
            saw_sbt_summary = true;
            tally.known = true;
            summary_ran += total.saturating_sub(skipped).max(passed + failed + errors);
            summary_ignored += skipped;
            summary_failed += failed + errors;
            continue;
        }
        // ScalaTest fallback summary:
        // `Tests: succeeded 3, failed 1, canceled 0, ignored 0, pending 0`
        if let Some(rest) = body.strip_prefix("Tests: ")
            && rest.contains("succeeded ")
            && rest.contains("failed ")
        {
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut ignored = 0usize;
            for part in rest.split(',') {
                let mut words = part.split_whitespace();
                let (Some(label), Some(num)) = (words.next(), words.next()) else {
                    continue;
                };
                let Ok(count) = num.parse::<usize>() else {
                    continue;
                };
                match label {
                    "succeeded" => succeeded = count,
                    "failed" => failed = count,
                    "canceled" | "ignored" | "pending" => ignored += count,
                    _ => {}
                }
            }
            scalatest_summary = Some((succeeded + failed, failed, ignored));
            saw_test_activity = true;
            continue;
        }
        // JUnit (`sbt-junit-interface`):
        // `Test run com.acme.TaxTest finished: 0 failed, 0 ignored, 2 total, 0.01s`
        if let Some(rest) = body.strip_prefix("Test run ")
            && let Some((class, _)) = rest.split_once(" finished:")
        {
            ran_class(&mut tally, class.trim());
            saw_test_activity = true;
            continue;
        }
        if let Some(rest) = body.strip_prefix("Test ")
            && let Some((name, _)) = rest.split_once(" failed:")
        {
            let name = name.trim();
            tally.push_failed(name);
            if let Some((class, _)) = name.rsplit_once('.') {
                ran_class(&mut tally, class);
            }
            saw_test_activity = true;
            continue;
        }
        // MUnit failure: `==> X com.acme.TaxSuite.computes vat  0.004s ...`
        if let Some(rest) = body.strip_prefix("==> X ") {
            let name = rest.split("  ").next().unwrap_or(rest).trim();
            tally.push_failed(name);
            if let Some((class, _)) = name.rsplit_once('.') {
                ran_class(&mut tally, class);
            }
            saw_test_activity = true;
            continue;
        }
        // ScalaTest test failure: `- computes vat *** FAILED ***`
        if let Some(rest) = body.strip_prefix("- ")
            && let Some((name, _)) = rest.split_once(" *** FAILED ***")
        {
            tally.push_failed(name.trim());
            saw_test_activity = true;
            continue;
        }
        if body.starts_with("- ") || body.starts_with("+ ") {
            saw_test_activity = true;
            continue;
        }
        if let Some(suite) = is_scala_suite_header(body) {
            suite_headers.push(suite.to_owned());
            continue;
        }
        if is_error
            && (body.contains("Compilation failed")
                || (body.contains("compileIncremental") && body.contains("failed"))
                || body.contains(".scala:")
                || body.contains(".java:"))
        {
            tally.errors += 1;
        }
    }
    if saw_sbt_summary {
        tally.ran = summary_ran;
        tally.ignored = summary_ignored;
        count_failures(&mut tally, summary_failed);
    } else if let Some((ran, failed, ignored)) = scalatest_summary {
        tally.known = true;
        tally.ran = ran;
        tally.ignored = ignored;
        count_failures(&mut tally, failed);
    }
    if saw_sbt_summary || saw_test_activity {
        for suite in suite_headers {
            ran_class(&mut tally, &suite);
        }
    }
    tally.mark_empty_if_zero();
    tally
}

enum CtestLineOutcome {
    Passed,
    Skipped,
    Failed,
}

/// Parses one CTest per-test status line such as:
/// `1/2 Test #1: math_test ........................   Passed    0.01 sec`
/// `2/2 Test #2: billing_test .....................***Failed    0.02 sec`
fn parse_ctest_result_line(trimmed: &str) -> Option<(String, CtestLineOutcome)> {
    let at = trimmed.find("Test #")?;
    let rest = &trimmed[at + "Test #".len()..];
    let (num, after) = rest.split_once(": ")?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (before_status, outcome) = if let Some((head, _)) = after.split_once("***Skipped") {
        (head, CtestLineOutcome::Skipped)
    } else if let Some((head, _)) = after.split_once("***Not Run (Disabled)") {
        (head, CtestLineOutcome::Skipped)
    } else if let Some((head, _)) = after
        .split_once("***Failed")
        .or_else(|| after.split_once("***Timeout"))
        .or_else(|| after.split_once("***Exception"))
        .or_else(|| after.split_once("***Not Run"))
    {
        (head, CtestLineOutcome::Failed)
    } else if let Some(idx) = after.rfind("Passed")
        && after[..idx].ends_with(|c: char| c.is_ascii_whitespace() || c == '.')
        && after[idx + "Passed".len()..]
            .chars()
            .next()
            .is_none_or(|c| c.is_ascii_whitespace())
    {
        (&after[..idx], CtestLineOutcome::Passed)
    } else {
        return None;
    };
    let mut name = before_status.trim_end();
    if name.ends_with("..") || name.ends_with(" .") {
        name = name.trim_end_matches('.').trim_end();
    }
    (!name.is_empty()).then(|| (name.to_owned(), outcome))
}

/// CMake `ctest`: parses per-test result lines, `100% tests passed, 0 tests failed out of N`,
/// `The following tests FAILED:`, `No tests were found!!!`, and CTest errors.
fn ctest_tally(text: &str) -> Tally {
    let mut tally = Tally::default();
    let mut in_failed_list = false;
    let mut per_test_passed = 0usize;
    let mut per_test_failed = 0usize;
    let mut per_test_skipped = 0usize;
    let mut summary_total: Option<(usize, usize)> = None;
    let mut saw_error_banner = false;

    for raw in text.lines() {
        let line = justless_core::view_util::strip_ansi_cow(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_failed_list = false;
            continue;
        }
        if trimmed == "No tests were found!!!" {
            tally.known = true;
            tally.no_tests_matched = true;
            continue;
        }
        if trimmed == "The following tests FAILED:" {
            in_failed_list = true;
            tally.known = true;
            continue;
        }
        if trimmed == "The following tests did not run:" {
            in_failed_list = false;
            continue;
        }
        if in_failed_list {
            if let Some((num, rest)) = trimmed.split_once(" - ")
                && !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit())
            {
                let name = rest.rsplit_once(" (").map_or(rest, |(head, _)| head).trim();
                if !name.is_empty() {
                    tally.push_failed(name);
                    tally
                        .names
                        .entry("*".into())
                        .or_default()
                        .insert(name.to_owned());
                }
                continue;
            }
            in_failed_list = false;
        }
        if let Some((name, outcome)) = parse_ctest_result_line(trimmed) {
            tally.known = true;
            tally
                .names
                .entry("*".into())
                .or_default()
                .insert(name.clone());
            match outcome {
                CtestLineOutcome::Passed => per_test_passed += 1,
                CtestLineOutcome::Skipped => per_test_skipped += 1,
                CtestLineOutcome::Failed => {
                    per_test_failed += 1;
                    tally.push_failed(&name);
                }
            }
            continue;
        }
        // `100% tests passed, 0 tests failed out of 2`
        if trimmed.contains("% tests passed,")
            && let Some((_, after_comma)) = trimmed.split_once("% tests passed,")
            && let Some(failed) = count_before_any(after_comma, &["tests", "test"])
            && let Some((_, out_of)) = after_comma.split_once("out of ")
            && let Some(total) = out_of
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<usize>().ok())
        {
            tally.known = true;
            summary_total = Some((total, failed));
            continue;
        }
        if trimmed.starts_with("RegularExpression::compile()")
            || trimmed.starts_with("CTest error:")
            || trimmed == "Errors while running CTest"
        {
            saw_error_banner = true;
        }
    }
    tally.ignored = per_test_skipped;
    if let Some((total, failed)) = summary_total {
        tally.ran = total
            .saturating_sub(per_test_skipped)
            .max(per_test_passed + per_test_failed);
        count_failures(&mut tally, failed.max(per_test_failed));
    } else if per_test_passed + per_test_failed + per_test_skipped > 0 {
        tally.ran = per_test_passed + per_test_failed;
        count_failures(&mut tally, per_test_failed);
    }
    if saw_error_banner && tally.ran == 0 && tally.failed.is_empty() && !tally.no_tests_matched {
        tally.errors += 1;
    }
    tally.mark_empty_if_zero();
    tally
}

/// The JUnit XML reports in a directory, with their modification times.
pub fn report_stamps(directory: &Path) -> BTreeMap<std::path::PathBuf, std::time::SystemTime> {
    let mut stamps = BTreeMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return stamps;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("TEST-")
            && name.ends_with(".xml")
            && let Ok(metadata) = entry.metadata()
            && metadata.is_file()
            && let Ok(modified) = metadata.modified()
        {
            stamps.insert(path, modified);
        }
    }
    stamps
}

/// Counts from the JUnit XML reports a step wrote, which say which classes ran
/// even when the console printed nothing, as Gradle does when tests pass and
/// Maven under `-q`. Reports that were there before the step and did not
/// change are left out.
pub fn merge_reports(
    tally: &mut Tally,
    directory: &Path,
    before: &BTreeMap<std::path::PathBuf, std::time::SystemTime>,
) {
    let after = report_stamps(directory);
    let (mut ran, mut ignored, mut suite_failures, mut failed) = (0, 0, 0, Vec::new());
    let mut classes = Vec::new();
    for (path, modified) in &after {
        if before.get(path) == Some(modified) {
            continue;
        }
        let Ok(text) = justless_core::text::read_regular_to_string(path) else {
            continue;
        };
        let Some(open) = text
            .split("<testsuite")
            .nth(1)
            .and_then(|rest| rest.split('>').next())
        else {
            continue;
        };
        let count = |name: &str| {
            attribute(open, name)
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0)
        };
        let tests = count("tests");
        let skipped = count("skipped");
        ran += tests.saturating_sub(skipped);
        ignored += skipped;
        suite_failures += count("failures") + count("errors");
        if let Some(name) = attribute(open, "name") {
            classes.push(name);
        }
        // `<testcase name="adds" classname="com.acme.TaxTest">` with a
        // `<failure>` or `<error>` before `</testcase>`. Self-closing
        // `<testcase .../>` elements have no child elements.
        for case in text.split("<testcase").skip(1) {
            let Some((head, after_head)) = case.split_once('>') else {
                continue;
            };
            if head.trim_end().ends_with('/') {
                continue;
            }
            let body = after_head.split("</testcase>").next().unwrap_or(after_head);
            if body.contains("<failure") || body.contains("<error") {
                let class = attribute(head, "classname").unwrap_or_default();
                let name = attribute(head, "name").unwrap_or_default();
                failed.push(format!("{class}.{name}"));
            }
        }
    }
    if classes.is_empty() {
        return;
    }
    tally.known = true;
    tally.ran = ran;
    tally.ignored = ignored;
    if !failed.is_empty() && tally.failed.iter().all(|name| name.starts_with(UNNAMED)) {
        tally.failed = failed;
    }
    count_failures(tally, suite_failures);
    for class in classes {
        ran_class(tally, &class);
    }
    if ran > 0 || ignored > 0 {
        tally.no_tests_matched = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_runner_config_reads_as_absent_only_when_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = Workspace {
            root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_path_buf(),
        };
        fs::write(dir.path().join("plain.ini"), "[pytest]\n").unwrap();
        fs::write(dir.path().join("latin1.ini"), b"caf\xe9\n").unwrap();
        fs::create_dir(dir.path().join("folder.json")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(dir.path().join("pipe.json"))
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(read_config(&workspace, "missing.ini"), Ok(None));
        assert_eq!(
            read_config(&workspace, "plain.ini"),
            Ok(Some("[pytest]\n".to_owned()))
        );
        for (rel, error) in [
            ("pipe.json", "not a regular file"),
            ("folder.json", "not a regular file"),
            ("latin1.ini", "stream did not contain valid UTF-8"),
        ] {
            assert_eq!(
                read_config(&workspace, rel),
                Err(format!(
                    "{rel} could not be read ({error}), so its test rules are unknown"
                )),
            );
        }
    }

    #[test]
    fn cargo_names_pair_with_their_binaries() {
        let stderr = "     Running unittests src/lib.rs (target/debug/deps/ledger_core-1a2b)\n     Running tests/totals.rs (target/debug/deps/totals-9f)\n   Doc-tests ledger_core\n";
        let stdout = "\nrunning 2 tests\ntest tax::tests::a ... ok\ntest tax::tests::b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed\n\nrunning 0 tests\n\ntest result: ok. 0 passed\n\nrunning 1 test\ntest ledger/src/tax.rs - tax::vat (line 3) ... ok\n\ntest result: ok. 1 passed\n";
        let tally = tally(Kind::Cargo, stdout, stderr);
        assert_eq!(tally.ran, 3);
        assert_eq!(tally.failed, ["tax::tests::b"]);
        assert_eq!(tally.doctests, 1);
        assert!(tally.names["ledger_core"].contains("tax::tests::a"));
        assert!(!tally.names.contains_key("totals"));
    }

    #[test]
    fn quiet_cargo_output_is_counted_from_its_summaries() {
        // `cargo test -q` prints dots and no `Running` lines.
        let stdout = "\nrunning 3 tests\n..F\nfailures:\n\n---- tax::tests::b stdout ----\npanicked\n\nfailures:\n    tax::tests::b\n\ntest result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 9 filtered out\n\nrunning 1 test\n.\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let quiet = tally(Kind::Cargo, stdout, "");
        assert_eq!(quiet.ran, 4);
        assert_eq!(quiet.failed, ["tax::tests::b"]);
        assert!(quiet.names.is_empty());
        assert_eq!(quiet.counts["*"], 5);
        // Named output counts each test once.
        let stdout = "\nrunning 2 tests\ntest a ... ok\ntest b ... FAILED\n\n---- b stdout ----\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n";
        let named = tally(Kind::Cargo, stdout, "");
        assert_eq!((named.ran, named.failed.len()), (2, 1));
    }

    #[test]
    fn cargo_failures_keep_their_binary_and_panic_block() {
        let stderr = "     Running unittests src/lib.rs (target/debug/deps/shop-1a2b)\n     Running tests/cart.rs (target/debug/deps/cart-9f)\n";
        let stdout = "\nrunning 2 tests\ntest adds ... FAILED\ntest keeps ... ok\n\nfailures:\n\n---- adds stdout ----\nprinted first\n\nthread 'adds' panicked at src/lib.rs:7:9:\nassertion `left == right` failed\n  left: 4\n right: 5\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\nfailures:\n    adds\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n\nrunning 1 test\ntest adds ... FAILED\n\nfailures:\n\n---- adds stdout ----\nthread 'adds' panicked at tests/cart.rs:3:5:\nempty cart\n\nfailures:\n    adds\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n";
        let tally = tally(Kind::Cargo, stdout, stderr);
        assert_eq!(tally.failures.len(), 2);
        assert_eq!(
            (
                tally.failures[0].target.as_str(),
                tally.failures[0].name.as_str()
            ),
            ("shop", "adds")
        );
        assert!(tally.failures[0].message.starts_with("printed first"));
        assert!(tally.failures[0].message.ends_with("display a backtrace"));
        assert_eq!(tally.failures[1].target, "cart");
        assert!(tally.failures[1].message.ends_with("empty cart"));
    }

    #[test]
    fn pytest_summary_lines_name_failures_and_passes() {
        let stdout = "PASSED tests/test_a.py::test_ok\nFAILED tests/test_a.py::test_bad - assert 1 == 2\nERROR tests/test_b.py::test_fixture - RuntimeError: boom\nERROR tests/test_c.py\n==== 1 failed, 1 passed, 2 errors in 0.10s ====\n";
        let tally = tally(Kind::Pytest, stdout, "");
        assert_eq!(tally.failed, ["tests/test_a.py::test_bad"]);
        assert_eq!(tally.names[""].len(), 3);
        let failures: Vec<(&str, &str)> = tally
            .failures
            .iter()
            .map(|failure| (failure.name.as_str(), failure.message.as_str()))
            .collect();
        assert_eq!(
            failures,
            [
                ("tests/test_a.py::test_bad", "assert 1 == 2"),
                ("tests/test_b.py::test_fixture", "RuntimeError: boom")
            ]
        );
    }

    #[test]
    fn go_names_top_level_tests_only() {
        let stdout = "=== RUN   TestVat\n--- PASS: TestVat (0.00s)\n=== RUN   TestCartSuite\n    --- FAIL: TestCartSuite/TestCountTwo (0.00s)\n--- FAIL: TestCartSuite (0.00s)\nFAIL\nFAIL\texample.com/shop/cart\t0.01s\nok  \texample.com/shop/price\t0.01s [no tests to run]\n";
        let tally = go_tally(stdout);
        assert_eq!(
            tally.names["*"],
            BTreeSet::from(["TestVat".to_owned(), "TestCartSuite".to_owned()])
        );
        assert_eq!(tally.packages, 2);
        assert!(
            tally
                .failed
                .contains(&"TestCartSuite/TestCountTwo".to_owned())
        );
    }

    #[test]
    fn pytest_options_follow_python_files_and_testpaths() {
        assert!(wildcard("test_*.py", "test_rates.py"));
        assert!(wildcard("*_tests.py", "invoice_tests.py"));
        assert!(!wildcard("test_*.py", "invoice_tests.py"));
        assert!(wildcard("check_?.py", "check_a.py"));
        let (files, paths) = ini_options(
            "[tool:pytest]\npython_files = check_*.py\n    *_tests.py\ntestpaths: tests\n[other]\npython_files = nope.py\n",
            "tool:pytest",
        )
        .unwrap();
        assert_eq!(files, ["check_*.py", "*_tests.py"]);
        assert_eq!(paths, ["tests"]);
        assert!(ini_options("[tox]\nenvlist = py3\n", "pytest").is_none());
        let mut runner = Runner::new(Kind::Pytest, "api".into(), Vec::new());
        assert!(runner.pytest_collects("api/tests/test_rates.py"));
        assert!(!runner.pytest_collects("api/tests/invoice_tests.py"));
        runner.python_files = files;
        runner.testpaths = vec!["api/tests".into()];
        assert!(runner.pytest_collects("api/tests/invoice_tests.py"));
        assert!(!runner.pytest_collects("api/scripts/check_a.py"));
    }

    #[test]
    fn examples_always_build() {
        let example = Target {
            kind: "example".into(),
            name: "weekly".into(),
            src: "examples/weekly.rs".into(),
            required: Vec::new(),
            test: false,
            doctest: false,
            harness: true,
            index_name: "reports_example_weekly".into(),
        };
        assert_eq!(example.flag(), None);
        assert_eq!(
            example.build_flag(),
            Some(vec!["--example".to_owned(), "weekly".to_owned()])
        );
        assert_eq!(example.describe("reports"), "reports --example weekly");
    }

    #[test]
    fn cargo_selection_flags_are_detected() {
        assert_eq!(cargo_selects(&["--offline", "--features", "x"]), None);
        assert_eq!(cargo_selects(&["-p", "api"]).as_deref(), Some("-p"));
        assert_eq!(cargo_selects(&["vat"]).as_deref(), Some("vat"));
        assert_eq!(cargo_selects(&["--", "--nocapture"]), None);
        assert_eq!(cargo_selects(&["--", "vat"]).as_deref(), Some("vat"));
        assert_eq!(cargo_selects(&["--test", "cli"]).as_deref(), Some("--test"));
    }

    #[test]
    fn runner_summaries_are_counted() {
        let pytest = pytest_tally(
            "FAILED tests/test_a.py::test_x - assert 1 == 2\n==== 1 failed, 3 passed, 1 skipped in 0.12s ====\n",
        );
        assert_eq!((pytest.ran, pytest.ignored), (4, 1));
        assert_eq!(pytest.failed, ["tests/test_a.py::test_x"]);
        let jest = js_tally("FAIL src/cart.test.ts\nTests:       1 failed, 6 passed, 7 total\n");
        assert_eq!(jest.ran, 7);
        assert_eq!(jest.failed, ["src/cart.test.ts"]);
        let vitest = js_tally(" Test Files  1 passed (1)\n      Tests  5 passed (5)\n");
        assert_eq!(vitest.ran, 5);
        let go = go_tally(
            "ok  \texample.com/shop/price\t(cached)\nok  \texample.com/shop/cart\t0.01s\n",
        );
        assert_eq!((go.packages, go.cached), (2, 1));
    }

    #[test]
    fn discovered_targets_get_the_index_names() {
        assert_eq!(
            auto_index_name("api", "src/main.rs").as_deref(),
            Some("api_bin")
        );
        assert_eq!(
            auto_index_name("ledger_core", "tests/totals.rs").as_deref(),
            Some("ledger_core_test_totals")
        );
        assert_eq!(
            auto_index_name("api", "src/bin/tool/main.rs").as_deref(),
            Some("api_bin_tool")
        );
    }

    #[test]
    fn features_follow_defaults_and_flags() {
        let package = Package {
            name: "p".into(),
            dir: String::new(),
            manifest: "Cargo.toml".into(),
            targets: Vec::new(),
            depends: BTreeSet::new(),
            features: BTreeMap::from([
                ("default".into(), vec!["a".into()]),
                ("a".into(), vec![]),
                ("b".into(), vec!["c".into()]),
                ("c".into(), vec![]),
            ]),
        };
        let enabled = enabled_features(&package, &[]).unwrap();
        assert!(enabled.contains("a") && !enabled.contains("b"));
        let enabled = enabled_features(&package, &["--features".into(), "b".into()]).unwrap();
        assert!(enabled.contains("c"));
        assert!(enabled_features(&package, &["--all-features".into()]).is_none());
    }

    #[test]
    fn nextest_selection_flags_and_tally_handle_binaries_retries_and_zero_tests() {
        assert_eq!(
            nextest_selects(&["--offline", "--features", "x", "-P", "ci"]),
            None
        );
        assert_eq!(nextest_selects(&["-E", "test(vat)"]).as_deref(), Some("-E"));
        assert_eq!(
            nextest_selects(&["--filterset=package(api)"]).as_deref(),
            Some("--filterset=package(api)")
        );
        assert_eq!(nextest_selects(&["-p", "api"]).as_deref(), Some("-p"));
        assert_eq!(
            nextest_selects(&["--archive-file", "tests.tar.zst"]).as_deref(),
            Some("--archive-file")
        );
        assert_eq!(
            nextest_selects(&["--run-ignored", "all"]).as_deref(),
            Some("--run-ignored")
        );
        assert_eq!(nextest_selects(&["--", "--nocapture"]), None);
        assert_eq!(nextest_selects(&["--", "vat"]).as_deref(), Some("vat"));
        assert_eq!(
            cargo_user_args(&words(&[
                "cargo",
                "nextest",
                "run",
                "--features",
                "extra",
                "--",
                "--nocapture"
            ])),
            ["--features", "extra"]
        );

        let stderr = concat!(
            "    Starting 3 tests across 2 binaries\n",
            "        PASS [   0.004s] ledger-core tax::tests::a\n",
            "       FLAKY 2/2 [   0.008s] ledger-core::totals total_ok\n",
            "        FAIL [   0.015s] (1/2) ledger-core tax::tests::b\n",
            "--- STDERR:              ledger-core tax::tests::b ---\n",
            "thread 'tax::tests::b' panicked at src/tax.rs:10:5:\n",
            "assertion failed\n",
            "------------\n",
            "     Summary [   0.120s] 3 tests run: 2 passed (1 flaky), 1 failed, 1 skipped\n",
            "        FAIL [   0.015s] ledger-core tax::tests::b\n",
        );
        let t = tally(Kind::Nextest, "", stderr);
        assert!(t.known);
        assert_eq!(t.ran, 3);
        assert_eq!(t.ignored, 1);
        assert_eq!(t.failed, ["tax::tests::b"]);
        assert!(t.names["ledger-core"].contains("tax::tests::a"));
        assert!(t.names["ledger-core::totals"].contains("total_ok"));
        assert_eq!(t.failures.len(), 1);
        assert_eq!(t.failures[0].target, "ledger-core");
        assert!(t.failures[0].message.contains("assertion failed"));
        assert!(!t.no_tests_matched);

        let empty = "     Summary [   0.010s] 0 tests run: 0 passed, 0 skipped\n";
        let empty_t = tally(Kind::Nextest, "", empty);
        assert!(empty_t.known);
        assert_eq!(empty_t.ran, 0);
        assert!(empty_t.no_tests_matched);
    }

    #[test]
    fn nextest_tally_counts_signals_aborts_and_leaks_and_judges_retries_by_the_last_attempt() {
        let stderr = "    Starting 7 tests across 1 binary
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
        let t = tally(Kind::Nextest, "", stderr);
        assert!(t.known);
        assert_eq!(t.ran, 7);
        assert_eq!(
            t.failed,
            [
                "tests::segfault",
                "tests::aborts",
                "tests::leaky",
                "tests::broken"
            ]
        );
        assert!(t.names["demo"].contains("tests::flaky"));
        let failures: Vec<&str> = t
            .failures
            .iter()
            .map(|failure| failure.name.as_str())
            .collect();
        assert_eq!(failures, t.failed);
        assert!(
            t.failures
                .iter()
                .all(|failure| failure.name != "tests::flaky"),
            "{:?}",
            t.failures
                .iter()
                .map(|failure| &failure.name)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn polyglot_js_and_rspec_selection_flags_and_discovery_patterns_are_accurate() {
        // Bun
        assert_eq!(bun_selects(&["--bail", "1", "--timeout", "5000"]), None);
        assert_eq!(
            bun_selects(&["--bail", "src/a.test.ts"]).as_deref(),
            Some("src/a.test.ts")
        );
        assert_eq!(bun_selects(&["--only"]).as_deref(), Some("--only"));
        assert!(is_bun_test_file("src/cart.test.ts"));
        assert!(is_bun_test_file("src/cart_spec.jsx"));
        assert!(!is_bun_test_file("tests/helpers.ts"));

        // Node --test
        assert!(is_node_test_command(&[
            "--experimental-strip-types",
            "--test"
        ]));
        assert!(!is_node_test_command(&["-e", "console.log(1)", "--test"]));
        assert_eq!(
            node_test_selects(&["--test", "--test-concurrency", "2"]),
            None
        );
        assert_eq!(
            node_test_selects(&["--test", "--test-name-pattern=vat"]).as_deref(),
            Some("--test-name-pattern=vat")
        );
        assert_eq!(
            node_test_selects(&["--test", "test/math.test.js"]).as_deref(),
            Some("test/math.test.js")
        );
        assert!(is_node_test_file("test/math.js"));
        assert!(is_node_test_file("src/math.test.mjs"));
        assert!(is_node_test_file("src/math-test.js"));
        assert!(!is_node_test_file("src/math.spec.js"));
        assert!(!is_node_test_file("tests/helper.js"));

        // Playwright
        assert_eq!(
            playwright_selects(&["--project", "chromium", "--workers", "2"]),
            None
        );
        assert_eq!(
            playwright_selects(&["--grep", "login"]).as_deref(),
            Some("--grep")
        );
        assert_eq!(
            playwright_selects(&["tests/auth.spec.ts"]).as_deref(),
            Some("tests/auth.spec.ts")
        );
        assert!(is_dot_test_or_spec_file("e2e/auth.spec.ts"));
        assert!(!is_dot_test_or_spec_file("e2e/helpers.ts"));

        // RSpec
        assert_eq!(rspec_selects(&["--format", "documentation"]), None);
        assert_eq!(rspec_selects(&["-e", "adds tax"]).as_deref(), Some("-e"));
        assert_eq!(
            rspec_selects(&["spec/order_spec.rb:12"]).as_deref(),
            Some("spec/order_spec.rb:12")
        );
    }

    #[test]
    fn polyglot_tallies_distinguish_zero_ran_from_failures_and_suite_errors() {
        // Bun passing + failing + 0 ran
        let bun = tally(
            Kind::Bun,
            "",
            "bun test v1.1.38\n\nsrc/billing.test.ts:\n(pass) Billing > ok [0.10ms]\n(fail) Billing > bad [1.20ms]\n 1 pass\n 1 fail\nRan 2 tests across 1 file. [4.00ms]\n",
        );
        assert!(bun.known);
        assert_eq!(bun.ran, 2);
        assert_eq!(bun.failed, ["src/billing.test.ts › Billing > bad"]);
        assert!(!bun.no_tests_matched);
        let bun_zero = tally(Kind::Bun, "", "bun test v1.1.38\n\n0 tests ran\n");
        assert!(bun_zero.no_tests_matched);

        // Node --test TAP & spec & 0 tests
        let node_tap = tally(
            Kind::NodeTest,
            "TAP version 13\n    not ok 1 - divides safely\n      ---\n      failureType: 'testCodeFailure'\n      ...\nnot ok 1 - Math\n  ---\n  failureType: 'subtestsFailed'\n  ...\n# tests 2\n# pass 1\n# fail 1\n# skipped 0\n",
            "",
        );
        assert!(node_tap.known);
        assert_eq!(node_tap.ran, 2);
        assert_eq!(node_tap.failed, ["divides safely"]);
        let node_zero = tally(
            Kind::NodeTest,
            "ℹ tests 0\nℹ pass 0\nℹ fail 0\nℹ skipped 0\n",
            "",
        );
        assert!(node_zero.known);
        assert_eq!(node_zero.ran, 0);
        assert!(node_zero.no_tests_matched);

        // Playwright
        let pw = tally(
            Kind::Playwright,
            "Running 2 tests using 1 worker\n  1) [chromium] › tests/auth.spec.ts:5:3 › login ───\n  1 failed\n  1 passed (2.1s)\n",
            "",
        );
        assert!(pw.known);
        assert_eq!(pw.ran, 2);
        assert_eq!(pw.failed, ["[chromium] › tests/auth.spec.ts:5:3 › login"]);
        let pw_zero = tally(Kind::Playwright, "", "Error: No tests found.\n");
        assert!(pw_zero.no_tests_matched);

        // RSpec
        let rspec = tally(
            Kind::Rspec,
            "Failed examples:\n\nrspec ./spec/order_spec.rb:6 # Order adds tax\n\n3 examples, 1 failure, 1 pending\n",
            "",
        );
        assert!(rspec.known);
        assert_eq!((rspec.ran, rspec.ignored), (2, 1));
        assert_eq!(rspec.failed, ["spec/order_spec.rb:6"]);
        let rspec_zero = tally(
            Kind::Rspec,
            "No examples found.\n\n0 examples, 0 failures\n",
            "",
        );
        assert!(rspec_zero.no_tests_matched);
        let rspec_err = tally(
            Kind::Rspec,
            "0 examples, 0 failures, 1 error occurred outside of examples\n",
            "",
        );
        assert_eq!(rspec_err.errors, 1);
        assert!(!rspec_err.no_tests_matched);

        // Jest suite-load crash vs No tests found
        let jest_crash = tally(
            Kind::Jest,
            "",
            "FAIL src/broken.test.ts\nTest Suites: 1 failed, 1 total\nTests:       0 total\n",
        );
        assert_eq!(jest_crash.errors, 1);
        assert!(!jest_crash.no_tests_matched);
        let jest_zero = tally(Kind::Jest, "", "No tests found, exiting with code 1\n");
        assert!(jest_zero.no_tests_matched);

        // Vitest `no tests` vs unhandled error
        let vitest_zero = tally(
            Kind::Vitest,
            " Test Files  no tests\n      Tests  no tests\n",
            "",
        );
        assert!(vitest_zero.no_tests_matched);
        let vitest_err = tally(
            Kind::Vitest,
            " Test Files  0 passed (0)\n      Tests  0 passed (0)\n     Errors  1 error\n",
            "",
        );
        assert_eq!(vitest_err.errors, 1);
        assert!(!vitest_err.no_tests_matched);
    }

    #[test]
    fn runner_selects_catch_go_double_dash_js_shard_and_attached_short_flags() {
        assert_eq!(
            scan_selects(&["--run=TestAlpha", "./..."], &GO_SPEC).as_deref(),
            Some("--run=TestAlpha")
        );
        assert_eq!(
            scan_selects(&["--skip", "TestSlow", "./..."], &GO_SPEC).as_deref(),
            Some("--skip")
        );
        assert_eq!(
            scan_selects(&["--list=Test.*", "./..."], &GO_SPEC).as_deref(),
            Some("--list=Test.*")
        );
        assert_eq!(
            scan_selects(&["-test.run=TestB", "./..."], &GO_SPEC).as_deref(),
            Some("-test.run=TestB")
        );
        assert_eq!(
            scan_selects(&["--fuzz=FuzzB", "./..."], &GO_SPEC).as_deref(),
            Some("--fuzz=FuzzB")
        );
        assert_eq!(scan_selects(&["--count", "1", "./..."], &GO_SPEC), None);
        assert_eq!(
            scan_selects(&["./...", "-args", "-myflag"], &GO_SPEC).as_deref(),
            Some("-args")
        );
        assert_eq!(
            scan_selects(&["./...", "--", "-myflag"], &GO_SPEC).as_deref(),
            Some("-myflag")
        );
        assert_eq!(scan_selects(&["./..."], &GO_SPEC), None);
        assert_eq!(
            scan_selects(&["--shard", "1/4"], &JS_SPEC).as_deref(),
            Some("--shard")
        );
        assert_eq!(
            scan_selects(&["--onlyFailures"], &JS_SPEC).as_deref(),
            Some("--onlyFailures")
        );
        assert_eq!(scan_selects(&["-f"], &JS_SPEC).as_deref(), Some("-f"));
        assert_eq!(scan_selects(&["-if"], &JS_SPEC).as_deref(), Some("-if"));
        assert_eq!(scan_selects(&["-bo"], &JS_SPEC).as_deref(), Some("-bo"));
        assert_eq!(scan_selects(&["-rfoo"], &JS_SPEC), None);
        assert_eq!(
            scan_selects(&["--selectProjects=web"], &JS_SPEC).as_deref(),
            Some("--selectProjects=web")
        );
        assert_eq!(scan_selects(&["-ea"], &RSPEC_SPEC).as_deref(), Some("-ea"));
        assert_eq!(
            scan_selects(&["-befoo"], &RSPEC_SPEC).as_deref(),
            Some("-befoo")
        );
        assert_eq!(
            scan_selects(&["-btfocus"], &RSPEC_SPEC).as_deref(),
            Some("-btfocus")
        );
        // `-f` takes a formatter argument, so `-fexample` must not trigger `-e`.
        assert_eq!(scan_selects(&["-fexample"], &RSPEC_SPEC), None);
        assert_eq!(
            scan_selects(&["-gfoo"], &PLAYWRIGHT_SPEC).as_deref(),
            Some("-gfoo")
        );
        assert_eq!(
            scan_selects(&["-xgfoo"], &PLAYWRIGHT_SPEC).as_deref(),
            Some("-xgfoo")
        );
        assert_eq!(
            scan_selects(&["-nfoo"], &DART_SPEC).as_deref(),
            Some("-nfoo")
        );
    }

    #[test]
    fn playwright_fail_on_flaky_tests_takes_no_value() {
        // A boolean flag must not swallow the file the command already names.
        assert_eq!(
            scan_selects(
                &["--fail-on-flaky-tests", "tests/login.spec.ts"],
                &PLAYWRIGHT_SPEC
            )
            .as_deref(),
            Some("tests/login.spec.ts")
        );
        assert_eq!(
            scan_selects(
                &["--fail-on-flaky-tests", "--workers", "2"],
                &PLAYWRIGHT_SPEC
            ),
            None
        );
    }

    #[test]
    fn rspec_and_pytest_exclusion_flags_keep_the_command_as_given() {
        // These flags narrow which files the base command runs, so a subset that
        // appends files could run one the base command never would.
        for tail in [
            &["--pattern", "spec/models/**/*_spec.rb"][..],
            &["--pattern=spec/models/**/*_spec.rb"][..],
            &["-P", "spec/models/**/*_spec.rb"][..],
            &["-Pspec/models/**/*_spec.rb"][..],
            &["--exclude-pattern", "spec/requests/**/*_spec.rb"][..],
            &["--default-path", "spec/unit"][..],
        ] {
            assert_eq!(
                scan_selects(tail, &RSPEC_SPEC).as_deref(),
                Some(tail[0]),
                "rspec {tail:?}"
            );
        }
        for tail in [
            &["--ignore", "tests/integration"][..],
            &["--ignore=tests/integration"][..],
            &["--ignore-glob", "tests/*_slow.py"][..],
            &["--deselect", "tests/test_api.py::test_call"][..],
            &["-k", "not slow"][..],
            &["-knot_slow"][..],
            &["-vk", "fast"][..],
        ] {
            assert_eq!(
                scan_selects(tail, &PYTEST_SPEC).as_deref(),
                Some(tail[0]),
                "pytest {tail:?}"
            );
        }
        // Value flags and plain switches still leave the command narrowable.
        assert_eq!(
            scan_selects(&["-q", "-x", "-m", "not slow"], &PYTEST_SPEC),
            None
        );
        assert_eq!(
            scan_selects(&["-p", "no:cacheprovider", "-rfE"], &PYTEST_SPEC),
            None
        );
        assert_eq!(
            scan_selects(&["--format", "documentation"], &RSPEC_SPEC),
            None
        );
    }

    /// `(selects, unknown, positional)` from a strict scan.
    fn strict(
        tail: &[&str],
        options: &Options,
        special: &dyn Fn(&str) -> Option<Word>,
    ) -> (Option<String>, Option<String>, Vec<String>) {
        let scan = strict_scan(tail, options, special);
        let positional = scan
            .positional
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        (scan.selects, scan.unknown, positional)
    }

    #[test]
    fn polyglot_commands_keep_plain_options_and_mark_any_other_as_selecting() {
        let none = |_: &str| None;
        let plain = |tail: &[&str], options: &Options, special: &dyn Fn(&str) -> Option<Word>| {
            let (selects, unknown, _) = strict(tail, options, special);
            assert_eq!((selects, unknown), (None, None), "{tail:?}");
        };
        let selects = |tail: &[&str], options: &Options, special: &dyn Fn(&str) -> Option<Word>| {
            strict(tail, options, special).0
        };
        let unknown = |tail: &[&str], options: &Options, special: &dyn Fn(&str) -> Option<Word>| {
            strict(tail, options, special).1
        };

        // dotnet test
        plain(
            &["--no-build", "-c", "Release", "--nologo"],
            &DOTNET_OPTIONS,
            &none,
        );
        plain(
            &["--logger", "trx", "--verbosity=minimal"],
            &DOTNET_OPTIONS,
            &none,
        );
        assert_eq!(
            strict(&["App.sln", "-f", "net8.0"], &DOTNET_OPTIONS, &none).2,
            ["App.sln"]
        );
        assert_eq!(
            selects(&["--filter", "Category=Unit"], &DOTNET_OPTIONS, &none).as_deref(),
            Some("--filter")
        );
        assert_eq!(
            selects(&["--settings", "ci.runsettings"], &DOTNET_OPTIONS, &none).as_deref(),
            Some("--settings")
        );
        // RunSettings arguments after `--` can filter too.
        assert_eq!(
            selects(&["--", "NUnit.Where=cat==Fast"], &DOTNET_OPTIONS, &none).as_deref(),
            Some("--")
        );
        assert_eq!(
            selects(&["--unheard-of"], &DOTNET_OPTIONS, &none).as_deref(),
            Some("--unheard-of")
        );
        assert_eq!(
            unknown(&["--list-tests"], &DOTNET_OPTIONS, &none).as_deref(),
            Some("--list-tests")
        );

        // Maven: `-D` properties are judged by name, attached or not.
        plain(
            &[
                "-B",
                "-q",
                "-Pci",
                "-T4",
                "-Dmaven.repo.local=/m2",
                "clean",
                "test",
            ],
            &MAVEN_OPTIONS,
            &maven_property,
        );
        assert_eq!(
            strict(
                &["-P", "ci", "clean", "test"],
                &MAVEN_OPTIONS,
                &maven_property
            )
            .2,
            ["clean", "test"]
        );
        for tail in [
            &["-Dtest=FeeTest", "test"][..],
            &["-Dit.test=FeeIT", "verify"],
            &["-Dsurefire.rerunFailingTestsCount=2", "test"],
            &["-DskipTests", "test"],
            &["-Dgroups=fast", "test"],
        ] {
            assert_eq!(
                selects(tail, &MAVEN_OPTIONS, &maven_property).as_deref(),
                Some(tail[0]),
                "{tail:?}"
            );
        }
        let joined = joined_properties(&["-D", "test=FeeTest", "-D", "-q", "test"], &["-D"]);
        assert_eq!(joined, ["-Dtest=FeeTest", "-D", "-q", "test"]);
        let words: Vec<&str> = joined.iter().map(String::as_str).collect();
        assert_eq!(
            selects(&words, &MAVEN_OPTIONS, &maven_property).as_deref(),
            Some("-Dtest=FeeTest")
        );
        assert_eq!(
            strict(&["-pl", "core", "test"], &MAVEN_OPTIONS, &maven_property),
            (Some("-pl".into()), None, vec!["test".to_owned()])
        );
        assert_eq!(
            unknown(&["--version"], &MAVEN_OPTIONS, &maven_property).as_deref(),
            Some("--version")
        );

        // Gradle
        plain(
            &[
                "test",
                "--info",
                "--offline",
                "-Porg.gradle.caching=true",
                "--max-workers",
                "2",
            ],
            &GRADLE_OPTIONS,
            &gradle_property,
        );
        assert_eq!(
            selects(
                &["test", "--tests", "com.acme.TaxTest"],
                &GRADLE_OPTIONS,
                &gradle_property
            )
            .as_deref(),
            Some("--tests")
        );
        assert_eq!(
            selects(
                &["-Dtest.single=TaxTest", "test"],
                &GRADLE_OPTIONS,
                &gradle_property
            )
            .as_deref(),
            Some("-Dtest.single=TaxTest")
        );
        assert_eq!(
            selects(
                &["test", "-x", "integrationTest"],
                &GRADLE_OPTIONS,
                &gradle_property
            )
            .as_deref(),
            Some("-x")
        );
        assert_eq!(
            unknown(&["test", "--continuous"], &GRADLE_OPTIONS, &gradle_property).as_deref(),
            Some("--continuous")
        );

        // PHPUnit: a path names the tests to run.
        plain(
            &["--colors=always", "--no-coverage", "--order-by", "random"],
            &PHPUNIT_OPTIONS,
            &none,
        );
        assert_eq!(
            strict(
                &["--testdox", "tests/MoneyTest.php"],
                &PHPUNIT_OPTIONS,
                &none
            )
            .2,
            ["tests/MoneyTest.php"]
        );
        assert_eq!(
            selects(&["--filter", "testAdds"], &PHPUNIT_OPTIONS, &none).as_deref(),
            Some("--filter")
        );
        assert_eq!(
            selects(&["--group=slow"], &PHPUNIT_OPTIONS, &none).as_deref(),
            Some("--group=slow")
        );
        assert_eq!(
            unknown(&["--list-tests"], &PHPUNIT_OPTIONS, &none).as_deref(),
            Some("--list-tests")
        );

        // mix test
        plain(
            &["--trace", "--seed", "0", "--max-failures", "1"],
            &MIX_OPTIONS,
            &none,
        );
        assert_eq!(
            strict(&["test/calc_test.exs:12"], &MIX_OPTIONS, &none).2,
            ["test/calc_test.exs:12"]
        );
        for flag in ["--only", "--exclude", "--failed", "--stale"] {
            assert_eq!(
                selects(&[flag, "slow"], &MIX_OPTIONS, &none).as_deref(),
                Some(flag)
            );
        }
        assert_eq!(
            unknown(&["--listen-on-stdin"], &MIX_OPTIONS, &none).as_deref(),
            Some("--listen-on-stdin")
        );

        // swift test
        plain(
            &[
                "-c",
                "release",
                "--parallel",
                "--num-workers",
                "2",
                "-Xswiftc",
                "-DCI",
            ],
            &SWIFT_OPTIONS,
            &none,
        );
        for flag in ["--filter", "--skip"] {
            assert_eq!(
                selects(&[flag, "CalcTests"], &SWIFT_OPTIONS, &none).as_deref(),
                Some(flag)
            );
        }
        assert_eq!(
            unknown(&["--list-tests"], &SWIFT_OPTIONS, &none).as_deref(),
            Some("--list-tests")
        );
        assert!(surefire_class("TaxTest"));
        assert!(surefire_class("TestTax"));
        assert!(surefire_class("TaxTests"));
        assert!(surefire_class("TaxTestCase"));
        assert!(!surefire_class("TaxIT"));
        assert!(!surefire_class("TaxSpec"));
    }

    #[test]
    fn polyglot_tallies_count_results_name_failures_and_flag_empty_selections() {
        // dotnet test: one summary per test assembly.
        let dotnet = tally(
            Kind::Dotnet,
            "  Failed Acme.Tests.CalcTests.Adds(a: 1) [3 ms]\n  Error Message:\n   Assert.Equal() Failure\nFailed!  - Failed:     1, Passed:     2, Skipped:     1, Total:     4, Duration: 9 ms - App.Tests.dll (net8.0)\nPassed!  - Failed:     0, Passed:     3, Skipped:     0, Total:     3, Duration: 2 ms - Lib.Tests.dll (net8.0)\n",
            "",
        );
        assert!(dotnet.known);
        assert_eq!((dotnet.ran, dotnet.ignored), (6, 1));
        assert_eq!(dotnet.failed, ["Acme.Tests.CalcTests.Adds(a: 1)"]);
        // One of seven results named its class: no class list.
        assert!(!dotnet.names.contains_key("*"));
        let legacy = tally(
            Kind::Dotnet,
            "Total tests: 3\n     Passed: 2\n     Failed: 1\n Total time: 1.2 Seconds\n",
            "",
        );
        assert_eq!((legacy.ran, legacy.failed.len()), (3, 1));
        let platform = tally(
            Kind::Dotnet,
            "Test run summary: Passed!\n  total: 2\n  failed: 0\n  succeeded: 2\n  skipped: 0\n  duration: 1s 120ms\n",
            "",
        );
        assert!(platform.known && platform.failed.is_empty());
        assert_eq!(platform.ran, 2);
        let build = tally(
            Kind::Dotnet,
            "/r/CalcTests.cs(3,1): error CS1002: ; expected\nBuild FAILED.\n",
            "",
        );
        assert!(build.errors > 0 && !build.no_tests_matched);

        // Maven Surefire: the Results summary wins over the per-class lines.
        let maven = tally(
            Kind::Maven,
            "[INFO] Running com.acme.TaxTest\n[ERROR] Tests run: 2, Failures: 1, Errors: 0, Skipped: 1, Time elapsed: 0.03 s <<< FAILURE! -- in com.acme.TaxTest\n[ERROR] com.acme.TaxTest.adds -- Time elapsed: 0.01 s <<< FAILURE!\n[INFO] Running com.acme.FeeTest\n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.01 s -- in com.acme.FeeTest\n[INFO] Results:\n[ERROR] Failures: \n[ERROR] Tests run: 3, Failures: 1, Errors: 0, Skipped: 1\n",
            "",
        );
        assert_eq!((maven.ran, maven.ignored), (2, 1));
        assert_eq!(maven.failed, ["com.acme.TaxTest.adds"]);
        assert_eq!(
            maven.names["*"].iter().collect::<Vec<_>>(),
            ["com.acme.FeeTest", "com.acme.TaxTest"]
        );
        let none = tally(
            Kind::Maven,
            "[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.2.5:test (default-test) on project billing: No tests matching pattern \"com.acme.TaxTest\" were executed! (Set -Dsurefire.failIfNoSpecifiedTests=false to ignore this error.)\n",
            "",
        );
        assert!(none.no_tests_matched && none.failed.is_empty());
        assert!(tally(Kind::Maven, "[ERROR] COMPILATION ERROR : \n", "").errors > 0);

        // Gradle: counts appear only when a test failed.
        let gradle = tally(
            Kind::Gradle,
            "com.acme.TaxTest > adds() FAILED\n    org.opentest4j.AssertionFailedError at TaxTest.kt:9\n\n3 tests completed, 1 failed, 1 skipped\n",
            "",
        );
        assert_eq!((gradle.ran, gradle.ignored), (2, 1));
        assert_eq!(gradle.failed, ["com.acme.TaxTest.adds()"]);
        let quiet = tally(Kind::Gradle, "> Task :test\n\nBUILD SUCCESSFUL in 1s\n", "");
        assert!(!quiet.known);
        let empty = tally(
            Kind::Gradle,
            "",
            "Execution failed for task ':test'.\n> No tests found for given includes: [com.acme.TaxTest](--tests filter)\n",
        );
        assert!(empty.no_tests_matched && empty.errors == 0);
        assert!(
            tally(
                Kind::Gradle,
                "",
                "Execution failed for task ':compileTestKotlin'.\n"
            )
            .errors
                > 0
        );

        // PHPUnit
        let ok = tally(Kind::Phpunit, "OK (3 tests, 5 assertions)\n", "");
        assert_eq!((ok.known, ok.ran), (true, 3));
        let failing = tally(
            Kind::Phpunit,
            "There was 1 failure:\n\n1) Acme\\Tests\\MoneyTest::testAdds\nFailed asserting that 2 is identical to 3.\n\nFAILURES!\nTests: 4, Assertions: 4, Failures: 1, Skipped: 1.\n",
            "",
        );
        assert_eq!((failing.ran, failing.ignored), (3, 1));
        assert_eq!(failing.failed, ["Acme\\Tests\\MoneyTest::testAdds"]);
        assert!(tally(Kind::Phpunit, "No tests executed!\n", "").no_tests_matched);
        assert!(
            tally(
                Kind::Phpunit,
                "PHP Parse error: syntax error in tests/ATest.php\n",
                ""
            )
            .errors
                > 0
        );

        // mix test: excluded tests are in the count but did not run.
        let mix = tally(
            Kind::Mix,
            "  1) test adds (CalcTest)\n     test/calc_test.exs:4\n\nFinished in 0.03 seconds\n1 doctest, 4 tests, 1 failure, 1 excluded, 1 skipped\n",
            "",
        );
        assert_eq!((mix.ran, mix.ignored, mix.doctests), (3, 1, 1));
        assert_eq!(mix.failed, ["adds (CalcTest)"]);
        let excluded = tally(Kind::Mix, "2 tests, 0 failures, 2 excluded\n", "");
        assert!(excluded.no_tests_matched);
        assert!(tally(Kind::Mix, "There are no tests to run\n", "").no_tests_matched);
        assert!(
            tally(
                Kind::Mix,
                "== Compilation error in file lib/calc.ex ==\n",
                ""
            )
            .errors
                > 0
        );

        // swift test: XCTest's last summary covers nested suites; Swift
        // Testing reports its own run.
        let swift = tally(
            Kind::Swift,
            "Test Case 'CalcTests.testAdds' failed (0.002 seconds)\n\t Executed 2 tests, with 1 failure (0 unexpected) in 0.002 (0.002) seconds\n\t Executed 3 tests, with 1 test skipped and 1 failure (0 unexpected) in 0.003 (0.003) seconds\n✘ Test \"halves\" failed after 0.001 seconds with 1 issue.\n✘ Test run with 2 tests in 1 suite failed after 0.001 seconds with 1 issue.\n",
            "",
        );
        assert_eq!((swift.ran, swift.ignored), (4, 1));
        assert_eq!(swift.failed, ["CalcTests.testAdds", "halves"]);
        assert!(
            tally(
                Kind::Swift,
                "",
                "warning: No matching test cases were run\n"
            )
            .no_tests_matched
        );
        assert!(
            tally(
                Kind::Swift,
                "error: emit-module command failed with exit code 1\n",
                ""
            )
            .errors
                > 0
        );

        // dotnet test: an assembly whose tests were all skipped.
        let skipped = tally(
            Kind::Dotnet,
            "Skipped! - Failed:     0, Passed:     0, Skipped:     2, Total:     2, Duration: 1 ms - Slow.Tests.dll (net8.0)\n",
            "",
        );
        assert_eq!((skipped.known, skipped.ran, skipped.ignored), (true, 0, 2));
        assert!(!skipped.no_tests_matched);

        // Elixir 1.19 keeps excluded tests out of the count, in parentheses.
        let mix = tally(
            Kind::Mix,
            "3 tests, 1 failure, 1 skipped (2 excluded)\n",
            "",
        );
        assert_eq!((mix.ran, mix.ignored, mix.failed.len()), (2, 1, 1));
        // Before 1.19 a run of no test prints only its failure count.
        assert!(tally(Kind::Mix, "Finished in 0.0 seconds\n0 failures\n", "").no_tests_matched);
        // Elixir 1.20 prints a result line, and the failures below it.
        let passed = tally(Kind::Mix, "\nResult: 3 passed\n", "");
        assert_eq!(
            (passed.known, passed.ran, passed.failed.len()),
            (true, 3, 0)
        );
        let failing = tally(
            Kind::Mix,
            "  1) test adds (CalcTest)\n     test/calc_test.exs:4\n\nResult: 447/455 passed (53/54 doctests, 393/403 tests), 2 skipped\nFailed: 7 tests, 1 doctest\n",
            "",
        );
        assert_eq!((failing.ran, failing.ignored), (455, 2));
        assert_eq!(failing.failed.len(), 8);
        assert_eq!(failing.failed[0], "adds (CalcTest)");
        assert!(tally(Kind::Mix, "\nResult: 0 tests, 2 excluded\n", "").no_tests_matched);
    }

    #[test]
    fn surefire_runs_nested_classes_of_a_selected_class_from_3_0_0_m6() {
        for (version, nested) in [
            ("3.0.0-M6", true),
            ("3.0.0", true),
            ("3.2.5", true),
            ("4.0.0-M1", true),
            ("3.0.0-M5", false),
            ("2.22.2", false),
            ("", false),
        ] {
            assert_eq!(surefire_version_runs_nested(version), nested, "{version}");
        }
        let pom = |plugin: &str| {
            vec![(
                "pom.xml".to_owned(),
                format!(
                    "<project>\n  <properties>\n    <surefire.version>3.2.5</surefire.version>\n  </properties>\n  <build><plugins>\n{plugin}\n  </plugins></build>\n</project>\n"
                ),
            )]
        };
        assert!(surefire_runs_nested(&pom(
            "<plugin><artifactId>maven-surefire-plugin</artifactId><version>3.1.2</version></plugin>"
        )));
        assert!(surefire_runs_nested(&pom(
            "<plugin><groupId>org.apache.maven.plugins</groupId><version>${surefire.version}</version><artifactId>maven-surefire-plugin</artifactId></plugin>"
        )));
        assert!(!surefire_runs_nested(&pom(
            "<plugin><artifactId>maven-surefire-plugin</artifactId><version>2.22.2</version></plugin>"
        )));
        // A version Maven picks is not pinned here.
        assert!(!surefire_runs_nested(&pom(
            "<plugin><artifactId>maven-compiler-plugin</artifactId><version>3.13.0</version></plugin>"
        )));
    }

    #[test]
    fn junit_reports_written_by_a_step_count_its_tests() {
        let dir = tempfile::TempDir::new().unwrap();
        let old = dir.path().join("TEST-com.acme.OldTest.xml");
        fs::write(
            &old,
            "<testsuite name=\"com.acme.OldTest\" tests=\"9\" skipped=\"0\"></testsuite>\n",
        )
        .unwrap();
        let before = report_stamps(dir.path());
        fs::write(
            dir.path().join("TEST-com.acme.TaxTest.xml"),
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<testsuite name=\"com.acme.TaxTest\" tests=\"3\" skipped=\"1\" failures=\"1\" errors=\"0\">\n",
                "  <testcase name=\"adds()\" classname=\"com.acme.TaxTest\" time=\"0.01\"/>\n",
                "  <testcase name=\"halves()\" classname=\"com.acme.TaxTest\" time=\"0.01\">\n",
                "    <failure message=\"expected: 1\" type=\"AssertionFailedError\">trace</failure>\n",
                "  </testcase>\n",
                "  <testcase name=\"slow()\" classname=\"com.acme.TaxTest\"><skipped/></testcase>\n",
                "</testsuite>\n"
            ),
        )
        .unwrap();
        fs::write(dir.path().join("notes.xml"), "<testsuite tests=\"5\"/>").unwrap();
        let mut gradle = tally(Kind::Gradle, "> Task :test FAILED\n", "");
        assert!(!gradle.known);
        merge_reports(&mut gradle, dir.path(), &before);
        assert!(gradle.known);
        // The report written before the step is not this step's.
        assert_eq!((gradle.ran, gradle.ignored), (2, 1));
        assert_eq!(gradle.failed, ["com.acme.TaxTest.halves()"]);
        assert_eq!(
            gradle.names["*"].iter().collect::<Vec<_>>(),
            ["com.acme.TaxTest"]
        );
        // A step that wrote no report leaves the tally as the console had it.
        let mut quiet = tally(Kind::Gradle, "BUILD SUCCESSFUL\n", "");
        let now = report_stamps(dir.path());
        merge_reports(&mut quiet, dir.path(), &now);
        assert!(!quiet.known);
        assert_eq!(report_dir(Kind::Maven), Some("target/surefire-reports"));
        assert_eq!(report_dir(Kind::Mix), None);
    }

    #[test]
    fn junit_reports_handle_self_closing_testcases_suite_errors_and_named_pipes() {
        let dir = tempfile::TempDir::new().unwrap();
        let before = report_stamps(dir.path());
        // Self-closing passing testcase followed by `<system-out>` mentioning `<error>`.
        fs::write(
            dir.path().join("TEST-com.acme.PassTest.xml"),
            concat!(
                "<testsuite name=\"com.acme.PassTest\" tests=\"1\" skipped=\"0\" failures=\"0\" errors=\"0\">\n",
                "  <testcase name=\"adds\" classname=\"com.acme.PassTest\" time=\"0.01\"/>\n",
                "  <system-out><![CDATA[handled <error> cleanly]]></system-out>\n",
                "</testsuite>\n"
            ),
        )
        .unwrap();
        let mut ok_tally = Tally::default();
        merge_reports(&mut ok_tally, dir.path(), &before);
        assert_eq!(ok_tally.ran, 1);
        assert!(
            ok_tally.failed.is_empty(),
            "passing self-closing testcase must not bleed into <system-out>: {:?}",
            ok_tally.failed
        );

        // A `@BeforeAll` error at `<testsuite>` level has no `<testcase>` child
        // and must keep the suite failure count rather than wiping console failures.
        let dir2 = tempfile::TempDir::new().unwrap();
        let before2 = report_stamps(dir2.path());
        fs::write(
            dir2.path().join("TEST-com.acme.BrokenSuite.xml"),
            "<testsuite name=\"com.acme.BrokenSuite\" tests=\"0\" skipped=\"0\" failures=\"0\" errors=\"1\"></testsuite>\n",
        )
        .unwrap();
        let mut suite_err = tally(
            Kind::Maven,
            "[ERROR] Tests run: 1, Failures: 0, Errors: 1, Skipped: 0\n",
            "",
        );
        merge_reports(&mut suite_err, dir2.path(), &before2);
        assert!(
            !suite_err.failed.is_empty(),
            "testsuite-level error must not be erased by empty testcase failures"
        );

        #[cfg(unix)]
        {
            let dir3 = tempfile::TempDir::new().unwrap();
            let before3 = report_stamps(dir3.path());
            let fifo = dir3.path().join("TEST-com.acme.PipeTest.xml");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            let path = dir3.path().to_path_buf();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut t = Tally::default();
                merge_reports(&mut t, &path, &before3);
                let _ = tx.send(t.known);
            });
            let known = rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("merge_reports blocked on a named pipe");
            assert!(!known);
        }
    }

    #[test]
    fn polyglot_command_scans_reject_slash_properties_dangling_d_and_phpunit_config_escapes() {
        let outer = tempfile::TempDir::new().unwrap();
        let outside_xml = outer.path().join("outside.xml");
        fs::write(
            &outside_xml,
            "<phpunit><testsuites><testsuite name=\"u\"><directory>tests</directory></testsuite></testsuites></phpunit>",
        )
        .unwrap();
        let root = outer.path().join("repo");
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("phpunit.xml"),
            "<phpunit><testsuites><testsuite name=\"u\"><directory>tests</directory></testsuite></testsuites></phpunit>",
        )
        .unwrap();
        fs::write(root.join("pom.xml"), "<project/>").unwrap();
        fs::write(root.join("build.gradle"), "plugins {}\n").unwrap();
        let ws = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let index = Index::open(&ws).unwrap();

        // MSBuild `/P:` and `/property:` are case-insensitive property flags.
        for flag in [
            "/P:VSTestTestCaseFilter=Foo",
            "/property:VSTestTestCaseFilter=Foo",
        ] {
            let runner = dotnet_command(&ws, &index, "", words(&["dotnet", "test", flag]), &[flag]);
            assert!(
                runner.selects.is_some(),
                "{flag} must be treated as selecting tests"
            );
        }

        // Bare `-D` before `-Dtest=Foo` must never swallow `-Dtest=Foo`.
        let mvn = maven_command(
            &ws,
            "",
            words(&["mvn", "-D", "-Dtest=TaxTest", "test"]),
            &["-D", "-Dtest=TaxTest", "test"],
        );
        assert!(
            mvn.selects.is_some(),
            "mvn -D -Dtest=TaxTest must be treated as selecting tests"
        );
        let gradle = gradle_command(
            &ws,
            "",
            words(&["gradle", "-D", "-Dtest.single=TaxTest", "test"]),
            &["-D", "-Dtest.single=TaxTest", "test"],
        );
        assert!(
            gradle.selects.is_some(),
            "gradle -D -Dtest.single=TaxTest must be treated as selecting tests"
        );

        // `phpunit -- -c phpunit.xml` stops option parsing at `--`.
        let after_sep = phpunit_command(
            &ws,
            "",
            words(&["phpunit", "--", "-c", "phpunit.xml"]),
            &["--", "-c", "phpunit.xml"],
        );
        assert!(
            after_sep.selects.is_some(),
            "phpunit -- -c must treat `--` as selecting"
        );

        // `phpunit -c` with a missing value must not silently use default phpunit.xml.
        let missing_val = phpunit_command(&ws, "", words(&["phpunit", "-c"]), &["-c"]);
        assert!(
            missing_val.selects.is_some() || missing_val.error.is_some(),
            "trailing phpunit -c must not silently fall back to phpunit.xml"
        );

        // `phpunit -c ../outside.xml` must not read outside the workspace.
        let escaped = phpunit_command(
            &ws,
            "",
            words(&["phpunit", "-c", "../outside.xml"]),
            &["-c", "../outside.xml"],
        );
        assert!(
            escaped.error.is_some() && escaped.discovery.dirs.is_empty(),
            "phpunit -c ../outside.xml must refuse paths outside the workspace"
        );
    }

    #[test]
    fn mocha_command_recognition_flags_and_config_parsing() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"test":"mocha --reporter spec"}}"#,
        )
        .unwrap();
        let ws = Workspace {
            root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_path_buf(),
        };
        let index = Index::empty(&ws);

        // Direct, local bin, npx, pnpm exec/dlx, yarn, bunx, and package.json scripts.
        for cmd in [
            &["mocha"][..],
            &["./node_modules/.bin/mocha"][..],
            &["npx", "mocha"][..],
            &["pnpm", "exec", "mocha"][..],
            &["pnpm", "dlx", "mocha"][..],
            &["yarn", "mocha"][..],
            &["bunx", "mocha"][..],
            &["npm", "test"][..],
            &["pnpm", "test"][..],
            &["yarn", "test"][..],
            &["bun", "run", "test"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert_eq!(r.kind, Kind::Mocha, "{cmd:?}");
            assert_eq!(r.selects, None, "{cmd:?}");
            assert_eq!(r.unknown, None, "{cmd:?}");
        }

        // All safe value-taking and plain flags must NOT be misread as positional paths.
        let safe = classify(
            &ws,
            &index,
            "",
            &words(&[
                "mocha",
                "--reporter",
                "spec",
                "-R",
                "dot",
                "--timeout",
                "5000",
                "-t",
                "2000",
                "--require",
                "./test/setup.js",
                "-r",
                "ts-node/register",
                "--extension",
                "ts,js",
                "--jobs",
                "4",
                "-j",
                "2",
                "--retries",
                "1",
                "--ui",
                "bdd",
                "-u",
                "tdd",
                "--slow",
                "75",
                "-s",
                "50",
                "--color",
                "--no-color",
                "--bail",
                "-b",
                "--parallel",
                "-p",
                "--exit",
                "--forbid-only",
                "--check-leaks",
            ]),
        );
        assert_eq!(safe.kind, Kind::Mocha);
        assert_eq!(safe.selects, None);
        assert_eq!(safe.unknown, None);
        assert_eq!(safe.mocha.requires, ["./test/setup.js", "ts-node/register"]);
        assert_eq!(safe.mocha.extensions, ["ts", "js"]);

        // Watch / help / version -> unknown (non-subsettable).
        for cmd in [
            &["mocha", "--watch"][..],
            &["mocha", "-w"][..],
            &["mocha", "-bw"][..],
            &["mocha", "--help"][..],
            &["mocha", "-h"][..],
            &["mocha", "--version"][..],
            &["mocha", "-V"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert!(r.unknown.is_some(), "{cmd:?} should be unknown");
        }

        // Filtering / scoping / custom config / positional / dangling value -> selects.
        for cmd in [
            &["mocha", "--grep", "tax"][..],
            &["mocha", "-g", "tax"][..],
            &["mocha", "-gtax"][..],
            &["mocha", "--fgrep", "tax"][..],
            &["mocha", "-f", "tax"][..],
            &["mocha", "--invert"][..],
            &["mocha", "-i"][..],
            &["mocha", "--spec", "test/a.test.js"][..],
            &["mocha", "--file", "test/pre.js"][..],
            &["mocha", "--exclude", "test/slow/**"][..],
            &["mocha", "--config", "custom.mocharc.json"][..],
            &["mocha", "test/a.test.js"][..],
            &["mocha", "--reporter"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert!(r.selects.is_some(), "{cmd:?} should set selects");
        }

        // Glob matching: `*` does not cross `/`, `**` crosses 0..N segments.
        assert!(glob_match_path("test/*.test.js", "test/a.test.js"));
        assert!(!glob_match_path("test/*.test.js", "test/sub/a.test.js"));
        assert!(glob_match_path("test/**/*.test.js", "test/a.test.js"));
        assert!(glob_match_path(
            "test/**/*.test.js",
            "test/sub/deep/a.test.js"
        ));

        // YAML `.mocharc.yml` parsing: specs, requires, and exclude fallback.
        fs::write(
            dir.path().join(".mocharc.yml"),
            "require:\n  - ./test/setup.ts\nextension: [ts]\nspec: 'tests/**/*.spec.ts'\nrecursive: true\n",
        )
        .unwrap();
        let yaml_r = classify(&ws, &index, "", &words(&["mocha"]));
        assert_eq!(yaml_r.discovery.custom, None);
        assert_eq!(yaml_r.mocha.specs, ["tests/**/*.spec.ts"]);
        assert_eq!(yaml_r.mocha.extensions, ["ts"]);
        assert_eq!(yaml_r.mocha.requires, ["./test/setup.ts"]);
        assert!(yaml_r.mocha.recursive);

        fs::write(
            dir.path().join(".mocharc.yml"),
            "exclude:\n  - test/slow/**\n",
        )
        .unwrap();
        let excluded = classify(&ws, &index, "", &words(&["mocha"]));
        assert!(excluded.discovery.custom.is_some());
    }

    #[test]
    fn minitest_and_rake_command_recognition_and_flag_scanning() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("test/models")).unwrap();
        fs::write(
            dir.path().join("test/models/order_test.rb"),
            "class OrderTest < Minitest::Test\n  def test_ok; end\nend\n",
        )
        .unwrap();
        fs::write(dir.path().join("Rakefile"), "Rake::TestTask.new\n").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root,
        };
        let index = Index::open(&ws).unwrap();

        for cmd in [
            &["rails", "test"][..],
            &["bin/rails", "test"][..],
            &["bundle", "exec", "rails", "test"][..],
            &["bundle", "exec", "bin/rails", "test"][..],
            &[
                "rails", "test", "-v", "-f", "-b", "-d", "-c", "--seed", "42",
            ][..],
            &["rake", "test"][..],
            &["bundle", "exec", "rake", "test"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert_eq!(r.kind, Kind::Minitest, "{cmd:?}");
            assert_eq!(r.selects, None, "{cmd:?}");
            assert_eq!(r.unknown, None, "{cmd:?}");
        }

        let rake = classify(&ws, &index, "", &words(&["rake", "test"]));
        assert!(rake.minitest_rake);

        for cmd in [
            &["rails", "test", "test/models"][..],
            &["rails", "test", "test/models/order_test.rb:5"][..],
            &["rails", "test", "-n", "test_ok"][..],
            &["rails", "test", "--name=/ok/"][..],
            &["rails", "test", "-e", "slow"][..],
            &["rails", "test", "--exclude", "slow"][..],
            &["rails", "test:models"][..],
            &["bundle", "exec", "rails", "test:system"][..],
            &["rake", "test", "TEST=test/models/order_test.rb"][..],
            &["rake", "test:models"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert_eq!(r.kind, Kind::Minitest, "{cmd:?}");
            assert!(r.selects.is_some(), "{cmd:?} should set selects");
        }

        for cmd in [
            &["rails", "test", "--help"][..],
            &["rails", "test", "-h"][..],
            &["rails", "test", "--version"][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert!(r.unknown.is_some(), "{cmd:?} should be unknown");
        }

        // Rakefile with RSpec task must NOT be classified as Minitest.
        fs::write(
            dir.path().join("Rakefile"),
            "RSpec::Core::RakeTask.new(:test)\n",
        )
        .unwrap();
        let rspec_rake = classify(&ws, &index, "", &words(&["rake", "test"]));
        assert!(rspec_rake.unknown.is_some());
    }

    #[test]
    fn zig_command_recognition_and_new_runner_tallies() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = Workspace {
            root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_path_buf(),
        };
        let index = Index::empty(&ws);

        let zig_file = classify(
            &ws,
            &index,
            "",
            &words(&["zig", "test", "-O", "ReleaseSafe", "src/billing.zig"]),
        );
        assert_eq!(zig_file.kind, Kind::ZigTest);
        assert_eq!(zig_file.selects, None);
        assert_eq!(
            zig_file.zig.as_ref().and_then(|z| z.target_file.as_deref()),
            Some("src/billing.zig")
        );
        assert!(!zig_file.zig.as_ref().unwrap().is_build);

        let zig_build = classify(&ws, &index, "", &words(&["zig", "build", "test"]));
        assert_eq!(zig_build.kind, Kind::ZigTest);
        assert!(zig_build.zig.as_ref().unwrap().is_build);

        let zig_filtered = classify(
            &ws,
            &index,
            "",
            &words(&["zig", "test", "--test-filter", "adds", "src/billing.zig"]),
        );
        assert!(zig_filtered.selects.is_some());

        for bad in [
            &["zig", "test", "--help"][..],
            &["zig", "test"][..],
            &["zig", "test", "a.zig", "b.zig"][..],
            &["zig", "test", "../outside.zig"][..],
        ] {
            let r = classify(&ws, &index, "", &words(bad));
            assert!(r.unknown.is_some(), "{bad:?} should be unknown");
        }

        // Mocha tallies
        let mocha = tally(
            Kind::Mocha,
            "  2 passing (15ms)\n  1 pending\n  1 failing\n\n  1) Tax computes vat:\n     AssertionError\n",
            "",
        );
        assert!(mocha.known);
        assert_eq!((mocha.ran, mocha.ignored), (3, 1));
        assert_eq!(mocha.failed, ["Tax computes vat"]);
        assert!(!mocha.no_tests_matched);
        assert!(tally(Kind::Mocha, "  0 passing (1ms)\n", "").no_tests_matched);
        assert!(tally(Kind::Mocha, "", "Error: No test files found: \"test\"\n").no_tests_matched);

        // Minitest tallies
        let mt = tally(
            Kind::Minitest,
            "Failure:\nOrderTest#test_total [test/models/order_test.rb:5]:\nExpected 3, got 2\n\nrails test test/models/order_test.rb:4\n\n3 runs, 4 assertions, 1 failures, 0 errors, 1 skips\n",
            "",
        );
        assert!(mt.known);
        assert_eq!((mt.ran, mt.ignored), (2, 1));
        assert!(mt.failed.iter().any(|f| f.contains("OrderTest#test_total")));
        assert!(
            tally(
                Kind::Minitest,
                "0 runs, 0 assertions, 0 failures, 0 errors, 0 skips\n",
                ""
            )
            .no_tests_matched
        );

        // Zig tallies
        let zig_ok = tally(Kind::ZigTest, "", "All 2 tests passed.\n");
        assert!(zig_ok.known);
        assert_eq!(zig_ok.ran, 2);
        assert!(!zig_ok.no_tests_matched);

        let zig_fail = tally(
            Kind::ZigTest,
            "",
            "1/2 billing.test.adds numbers...FAIL (TestExpectedEqual)\n1 passed; 0 skipped; 1 failed.\n",
        );
        assert!(zig_fail.known);
        assert_eq!(zig_fail.ran, 2);
        assert_eq!(zig_fail.failed, ["billing.test.adds numbers"]);

        let zig_zero = tally(Kind::ZigTest, "", "All 0 tests passed.\n");
        assert!(zig_zero.no_tests_matched);

        let zig_err = tally(
            Kind::ZigTest,
            "",
            "src/billing.zig:4:5: error: expected type 'i32'\n",
        );
        assert_eq!(zig_err.errors, 1);
        assert!(!zig_err.no_tests_matched);
    }

    #[test]
    fn bazel_command_recognition_flags_auto_detect_and_tallies() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("MODULE.bazel"), "module(name = \"demo\")\n").unwrap();
        fs::create_dir_all(dir.path().join("services/orders")).unwrap();
        fs::write(
            dir.path().join("services/orders/BUILD.bazel"),
            "cc_test(name = \"orders_test\", srcs = [\"orders_test.cc\"])\n",
        )
        .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let index = Index::open(&ws).unwrap();

        // Auto-detects Bazel workspace with MODULE.bazel + BUILD.bazel.
        let detected = detect(&ws, &index, None).unwrap();
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].kind, Kind::BazelTest);
        assert_eq!(detected[0].base, ["bazel", "test", "//..."]);

        // Wildcard scopes + safe startup/test flags + wrappers (`bazel`, `bazelisk`).
        for (cwd, cmd, expected_scopes, expected_prefix) in [
            (
                "",
                &["bazel", "test", "//..."][..],
                vec![BazelScope::Recursive(String::new())],
                &["bazel", "test"][..],
            ),
            (
                "",
                &["bazelisk", "test", "//services/..."][..],
                vec![BazelScope::Recursive("services".into())],
                &["bazelisk", "test"][..],
            ),
            (
                "",
                &[
                    "bazel",
                    "test",
                    "--test_output=errors",
                    "--jobs=4",
                    "--build_tests_only",
                    "//services/orders:all",
                ][..],
                vec![BazelScope::PackageAll("services/orders".into())],
                &[
                    "bazel",
                    "test",
                    "--test_output=errors",
                    "--jobs=4",
                    "--build_tests_only",
                ][..],
            ),
            (
                "",
                &["bazel", "test", "//services/orders:*"][..],
                vec![BazelScope::PackageAll("services/orders".into())],
                &["bazel", "test"][..],
            ),
            (
                "services/orders",
                &["bazel", "test", ":all"][..],
                vec![BazelScope::PackageAll("services/orders".into())],
                &["bazel", "test"][..],
            ),
            (
                "services/orders",
                &["bazel", "test", ":*"][..],
                vec![BazelScope::PackageAll("services/orders".into())],
                &["bazel", "test"][..],
            ),
            (
                "",
                &[
                    "bazel",
                    "--output_base=/tmp/b",
                    "--noworkspace_rc",
                    "--bazelrc=/dev/null",
                    "test",
                    "--",
                    "//...",
                ][..],
                vec![BazelScope::Recursive(String::new())],
                &[
                    "bazel",
                    "--output_base=/tmp/b",
                    "--noworkspace_rc",
                    "--bazelrc=/dev/null",
                    "test",
                    "--",
                ][..],
            ),
        ] {
            let r = classify(&ws, &index, cwd, &words(cmd));
            assert_eq!(r.kind, Kind::BazelTest, "{cmd:?}");
            assert_eq!(r.selects, None, "{cmd:?}");
            assert_eq!(r.unknown, None, "{cmd:?}");
            let cfg = r.bazel.as_ref().expect("bazel config");
            assert_eq!(cfg.scopes, expected_scopes, "{cmd:?}");
            assert_eq!(cfg.prefix, expected_prefix, "{cmd:?}");
        }

        // Narrowing flags, concrete targets, negative exclusions -> Mode::Command (`selects`).
        for cmd in [
            &["bazel", "test", "//services/orders:orders_test"][..],
            &["bazel", "test", "//services/orders"][..],
            &["bazel", "test", "--test_filter=Tax", "//..."][..],
            &["bazel", "test", "--test_filter", "Tax", "//..."][..],
            &["bazel", "test", "--test_tag_filters=-slow", "//..."][..],
            &["bazel", "test", "--test_size_filters=small", "//..."][..],
            &["bazel", "test", "--test_lang_filters=cc", "//..."][..],
            &["bazel", "test", "--build_tag_filters=-manual", "//..."][..],
            &["bazel", "test", "--config=ci", "//..."][..],
            &["bazel", "test", "--build_manual_tests", "//..."][..],
            &["bazel", "test", "//...", "-//docs/..."][..],
            &["bazel", "test", "--", "//...", "-//docs/..."][..],
            &["bazel", "test", "@other//..."][..],
            &["bazel", "test", "--unknown_flag", "//..."][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert_eq!(r.kind, Kind::BazelTest, "{cmd:?}");
            assert!(r.selects.is_some(), "{cmd:?} must keep Mode::Command");
        }

        // Watch / help / version / nobuild / custom bazelrc / unknown startup / non-test -> unknown.
        for cmd in [
            &["bazel", "test", "--watch", "//..."][..],
            &["bazel", "test", "--help"][..],
            &["bazel", "test", "-h"][..],
            &["bazel", "test", "--version"][..],
            &["bazel", "test", "--nobuild", "//..."][..],
            &["bazel", "test", "--test_summary=none", "//..."][..],
            &["bazel", "test"][..],
            &["bazel", "build", "//..."][..],
            &["bazel", "--bazelrc=custom.bazelrc", "test", "//..."][..],
            &["bazel", "--unknown_startup_flag", "test", "//..."][..],
        ] {
            let r = classify(&ws, &index, "", &words(cmd));
            assert!(r.unknown.is_some(), "{cmd:?} must be rejected as unknown");
        }

        // `.bazelrc` with default test filter flags sets `discovery.custom` unless `--noworkspace_rc`.
        fs::write(root.join(".bazelrc"), "test:ci --test_tag_filters=-slow\n").unwrap();
        let scoped_rc = classify(&ws, &index, "", &words(&["bazel", "test", "//..."]));
        assert_eq!(scoped_rc.discovery.custom, None);

        fs::write(root.join(".bazelrc"), "test --test_tag_filters=-slow\n").unwrap();
        let filtered_rc = classify(&ws, &index, "", &words(&["bazel", "test", "//..."]));
        assert!(filtered_rc.discovery.custom.is_some());
        let ignored_rc = classify(
            &ws,
            &index,
            "",
            &words(&["bazel", "--noworkspace_rc", "test", "//..."]),
        );
        assert_eq!(ignored_rc.discovery.custom, None);

        // Bazel tallies: pass, cached pass, failures/timeout/flaky, build failure, skipped, zero.
        let passed = tally(
            Kind::BazelTest,
            "//lib:math_test                                                 PASSED in 0.1s\n\
             //app:app_test                                         (cached) PASSED in 0.2s\n\
             Executed 1 out of 2 tests: 2 tests pass.\n",
            "",
        );
        assert!(passed.known);
        assert_eq!(passed.ran, 2);
        assert_eq!(passed.cached, 1);
        assert_eq!(passed.files, Some(2));
        assert!(passed.failed.is_empty());
        assert!(!passed.no_tests_matched);

        // All cached: `Executed 0 out of 2 tests: 2 tests pass.` is NOT zero-ran!
        let all_cached = tally(
            Kind::BazelTest,
            "//lib:math_test                                        (cached) PASSED in 0.1s\n\
             //app:app_test                                         (cached) PASSED in 0.1s\n\
             Executed 0 out of 2 tests: 2 tests pass.\n",
            "",
        );
        assert!(all_cached.known);
        assert_eq!(all_cached.ran, 2);
        assert_eq!(all_cached.cached, 2);
        assert!(!all_cached.no_tests_matched);

        // Failure + Timeout + Flaky + deduplicated FAIL stream line.
        let mixed = tally(
            Kind::BazelTest,
            "FAIL: //app:app_test (see /tmp/test.log)\n\
             //lib:math_test                                                 PASSED in 0.1s\n\
             //app:app_test                                                  FAILED in 0.3s\n\
             //app:slow_test                                                TIMEOUT in 60.0s\n\
             //app:net_test                                                   FLAKY, failed in 1 out of 3 in 0.5s\n\
             Executed 4 out of 4 tests: 1 test passes, 1 was flaky and 2 fail locally.\n",
            "",
        );
        assert!(mixed.known);
        assert_eq!(mixed.ran, 4);
        assert_eq!(mixed.failed, ["//app:app_test", "//app:slow_test"]);
        assert_eq!(mixed.errors, 0);
        assert!(!mixed.no_tests_matched);

        // FAILED TO BUILD must record error and NEVER set `no_tests_matched`.
        let build_fail = tally(
            Kind::BazelTest,
            "ERROR: /ws/lib/BUILD.bazel:3:11: Compiling lib/math.cc failed: (Exit 1)\n\
             //lib:math_test                                        FAILED TO BUILD\n\
             Executed 0 out of 1 test: 1 fails to build.\n",
            "",
        );
        assert!(build_fail.known);
        assert!(build_fail.errors >= 1);
        assert_eq!(build_fail.failed, ["//lib:math_test"]);
        assert!(!build_fail.no_tests_matched);

        // Skipped test is ignored, NOT zero-ran.
        let skipped = tally(
            Kind::BazelTest,
            "//app:linux_test                                                SKIPPED\n\
             Executed 0 out of 1 test: 1 was skipped.\n",
            "",
        );
        assert!(skipped.known);
        assert_eq!(skipped.ignored, 1);
        assert!(!skipped.no_tests_matched);

        // Zero tests found -> `no_tests_matched`.
        let zero_info = tally(
            Kind::BazelTest,
            "",
            "INFO: No test targets were found, yet testing was requested\n",
        );
        assert!(zero_info.known);
        assert!(zero_info.no_tests_matched);

        let zero_exec = tally(
            Kind::BazelTest,
            "Executed 0 out of 0 tests: 0 tests pass.\n",
            "",
        );
        assert!(zero_exec.known);
        assert!(zero_exec.no_tests_matched);

        // Unknown command fallback also recognizes Bazel output.
        let cmd_tally = tally(
            Kind::Command,
            "//lib:math_test PASSED in 0.1s\nExecuted 1 out of 1 test: 1 test passes.\n",
            "",
        );
        assert!(cmd_tally.known);
        assert_eq!(cmd_tally.ran, 1);
    }

    #[test]
    fn pytest_go_cargo_and_nextest_edge_case_filters_and_tallies_are_sound() {
        // 1. pytest: `-k` (separate, `=`, attached, bundled short flags), `--deselect`,
        //    and non-run modes (`--collect-only`, `--co`, `--fixtures`, `--markers`, `--version`).
        assert_eq!(
            scan_selects(&["-k", "foo and not bar"], &PYTEST_SPEC).as_deref(),
            Some("-k")
        );
        assert_eq!(
            scan_selects(&["-k=test_tax[0.2]"], &PYTEST_SPEC).as_deref(),
            Some("-k=test_tax[0.2]")
        );
        assert_eq!(
            scan_selects(&["-ktest_vat"], &PYTEST_SPEC).as_deref(),
            Some("-ktest_vat")
        );
        assert_eq!(
            scan_selects(&["-vk", "test_vat"], &PYTEST_SPEC).as_deref(),
            Some("-vk")
        );
        assert_eq!(
            scan_selects(&["--deselect=tests/test_a.py::test_x[1]"], &PYTEST_SPEC).as_deref(),
            Some("--deselect=tests/test_a.py::test_x[1]")
        );
        assert_eq!(scan_selects(&["-q", "-m", "unit"], &PYTEST_SPEC), None);

        // pytest tally: ANSI colors, `file or directory not found`, xfailed/xpassed, no tests ran.
        let pt_ansi = tally(
            Kind::Pytest,
            "\x1b[31mFAILED tests/test_a.py::test_rate[0.2] - assert 1 == 2\x1b[0m\n\
             \x1b[33mERROR: file or directory not found: tests/missing.py\x1b[0m\n\
             \x1b[32m==== 1 failed, 2 passed, 1 xfailed, 1 xpassed, 1 skipped in 0.14s ====\x1b[0m\n",
            "",
        );
        assert!(pt_ansi.known);
        assert_eq!(pt_ansi.ran, 5);
        assert_eq!(pt_ansi.ignored, 1);
        assert_eq!(pt_ansi.failed, ["tests/test_a.py::test_rate[0.2]"]);
        assert_eq!(pt_ansi.not_found, ["tests/missing.py"]);
        assert!(!pt_ansi.no_tests_matched);

        let pt_empty = tally(Kind::Pytest, "==== no tests ran in 0.01s ====\n", "");
        assert!(pt_empty.known);
        assert_eq!(pt_empty.ran, 0);
        assert!(pt_empty.no_tests_matched);

        // 2. go test: `-json` NDJSON events (top-level, subtest slash, skip, cached package)
        //    and plain-text top-level `--- SKIP:`.
        let go_json = tally(
            Kind::Go,
            concat!(
                "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestVat/sub_case\"}\n",
                "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestVat\"}\n",
                "{\"Action\":\"skip\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestDb\"}\n",
                "{\"Action\":\"fail\",\"Package\":\"example.com/shop/cart\",\"Test\":\"TestCart/empty\"}\n",
                "{\"Action\":\"fail\",\"Package\":\"example.com/shop/cart\",\"Test\":\"TestCart\"}\n",
                "{\"Action\":\"output\",\"Package\":\"example.com/shop/price\",\"Output\":\"ok  \\texample.com/shop/price\\t(cached)\\n\"}\n",
                "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\"}\n",
                "{\"Action\":\"fail\",\"Package\":\"example.com/shop/cart\"}\n",
            ),
            "",
        );
        assert!(go_json.known);
        assert_eq!(go_json.ran, 4);
        assert_eq!(go_json.ignored, 1);
        assert_eq!(go_json.packages, 2);
        assert_eq!(go_json.cached, 1);
        assert_eq!(go_json.failed, ["TestCart/empty", "TestCart"]);
        assert!(go_json.names["*"].contains("TestVat"));
        assert!(go_json.names["*"].contains("TestDb"));
        assert!(go_json.names["*"].contains("TestCart"));
        assert!(!go_json.names["*"].contains("TestVat/sub_case"));

        let go_skip_plain = tally(
            Kind::Go,
            "=== RUN   TestSkipMe\n--- SKIP: TestSkipMe (0.00s)\n    skip_test.go:4: skipped\nPASS\nok  \texample.com/shop/price\t0.01s\n",
            "",
        );
        assert!(go_skip_plain.known);
        assert_eq!(go_skip_plain.ignored, 1);
        assert!(go_skip_plain.names["*"].contains("TestSkipMe"));

        // 3. nextest: `-E`, `-E=`, attached `-Eexpr`, `--filterset`, `--filter-expr`,
        //    `--default-filter`, and ANSI-colored stderr status lines.
        for args in [
            &["-E", "package(api) & test(/^tax::/)"][..],
            &["-E=binary_id(api::cli) + test(=exact_case)"][..],
            &["-Etest(vat)"][..],
            &["--filterset", "not test(slow)"][..],
            &["--filter-expr", "test(vat)"][..],
            &["--default-filter", "all()"][..],
        ] {
            assert!(
                nextest_selects(args).is_some(),
                "expected nextest selector detection for {args:?}"
            );
        }
        let nx_ansi = tally(
            Kind::Nextest,
            "",
            "\x1b[1;32m        PASS\x1b[0m [   0.003s] demo-pkg::cli integration_case\n\
             \x1b[1;32m     Summary\x1b[0m [   0.010s] 1 test run: 1 passed, 0 skipped\n",
        );
        assert!(nx_ansi.known);
        assert_eq!(nx_ansi.ran, 1);
        assert!(nx_ansi.names["demo-pkg::cli"].contains("integration_case"));

        // 4. cargo tally: ANSI-colored output + integration test target with hyphens.
        let cg_ansi = tally(
            Kind::Cargo,
            "\nrunning 1 test\ntest integration_ok ... \x1b[32mok\x1b[0m\n\ntest result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            "\x1b[1;32m     Running\x1b[0m tests/my-cli.rs (target/debug/deps/my_cli-9a8b7c)\n",
        );
        assert!(cg_ansi.known);
        assert_eq!(cg_ansi.ran, 1);
        assert!(cg_ansi.names["my_cli"].contains("integration_ok"));

        // 5. All 25 runner kinds have distinct non-empty labels, valid units, and deterministic serde tags.
        let kinds = Kind::all();
        assert_eq!(kinds.len(), 25);
        let mut serialized = BTreeSet::new();
        for kind in kinds {
            assert!(!kind.label().is_empty(), "{kind:?}");
            assert!(!kind.unit().is_empty(), "{kind:?}");
            let tag = serde_json::to_value(kind).unwrap();
            let s = tag.as_str().expect("runner kind must serialize as string");
            assert!(serialized.insert(s.to_owned()), "duplicate kind tag {s}");
        }
    }

    #[test]
    fn ctest_and_sbt_command_recognition_flags_auto_detect_and_tallies() {
        // 1. CMake / CTest auto-detect, flag classification, and tallies.
        let dir_c = tempfile::TempDir::new().unwrap();
        fs::write(
            dir_c.path().join("CMakeLists.txt"),
            concat!(
                "cmake_minimum_required(VERSION 3.16)\n",
                "project(demo CXX)\n",
                "enable_testing()\n",
                "add_executable(math_test tests/math_test.cpp)\n",
                "add_test(NAME math_test COMMAND math_test)\n",
            ),
        )
        .unwrap();
        let root_c = dir_c.path().canonicalize().unwrap();
        let ws_c = Workspace {
            root: root_c.clone(),
            cwd: root_c.clone(),
            state: root_c.join(".justless"),
            origin: root_c.clone(),
        };
        let idx_c = Index::open(&ws_c).unwrap();
        let detected_c = detect(&ws_c, &idx_c, None).unwrap();
        assert_eq!(detected_c.len(), 1);
        assert_eq!(detected_c[0].kind, Kind::Ctest);
        assert_eq!(detected_c[0].base, ["ctest"]);

        for cmd in [
            &["ctest"][..],
            &["ctest", "--output-on-failure"][..],
            &["ctest", "--test-dir", "build", "--output-on-failure", "-j4"][..],
            &["ctest", "--test-dir=build", "-C", "Release", "--verbose"][..],
            &["ctest", "--no-tests=error", "--stop-on-failure"][..],
        ] {
            let r = classify(&ws_c, &idx_c, "", &words(cmd));
            assert_eq!(r.kind, Kind::Ctest, "{cmd:?}");
            assert_eq!(r.selects, None, "{cmd:?}");
            assert_eq!(r.unknown, None, "{cmd:?}");
            assert!(r.ctest.is_some(), "{cmd:?}");
        }

        // Narrowing flags -> Mode::Command (`selects`).
        for cmd in [
            &["ctest", "-R", "math"][..],
            &["ctest", "--tests-regex=math"][..],
            &["ctest", "-Rmath"][..],
            &["ctest", "-E", "slow"][..],
            &["ctest", "--exclude-regex", "slow"][..],
            &["ctest", "-L", "unit"][..],
            &["ctest", "-LE", "flaky"][..],
            &["ctest", "-I", "1,5"][..],
            &["ctest", "--rerun-failed"][..],
            &["ctest", "--preset", "ci"][..],
            &["ctest", "--unknown-flag"][..],
        ] {
            let r = classify(&ws_c, &idx_c, "", &words(cmd));
            assert_eq!(r.kind, Kind::Ctest, "{cmd:?}");
            assert!(r.selects.is_some(), "{cmd:?} must keep Mode::Command");
        }

        // Non-run / quiet / list modes -> unknown.
        for cmd in [
            &["ctest", "-N"][..],
            &["ctest", "--show-only=json-v1"][..],
            &["ctest", "-Q"][..],
            &["ctest", "--quiet"][..],
            &["ctest", "--help"][..],
            &["ctest", "--version"][..],
            &["ctest", "--list-presets"][..],
        ] {
            let r = classify(&ws_c, &idx_c, "", &words(cmd));
            assert!(r.unknown.is_some(), "{cmd:?} must be unknown");
        }

        // CTest tallies: passing, failing/timeout/Not Run, skipped, zero-found, regex error.
        let ct_ok = tally(
            Kind::Ctest,
            concat!(
                "Test project /tmp/build\n",
                "    Start 1: math.add\n",
                "1/2 Test #1: math.add .........................   Passed    0.01 sec\n",
                "    Start 2: billing_test\n",
                "2/2 Test #2: billing_test .....................   Passed    0.02 sec\n",
                "\n100% tests passed, 0 tests failed out of 2\n",
            ),
            "",
        );
        assert!(ct_ok.known);
        assert_eq!(ct_ok.ran, 2);
        assert!(ct_ok.failed.is_empty());
        assert!(!ct_ok.no_tests_matched);
        assert!(ct_ok.names["*"].contains("math.add"));
        assert!(ct_ok.names["*"].contains("billing_test"));

        let ct_fail = tally(
            Kind::Ctest,
            concat!(
                "1/3 Test #1: math_test ........................   Passed    0.01 sec\n",
                "2/3 Test #2: billing_test .....................***Failed    0.02 sec\n",
                "3/3 Test #3: slow_test ........................***Timeout   5.00 sec\n",
                "\n33% tests passed, 2 tests failed out of 3\n\n",
                "The following tests FAILED:\n",
                "\t  2 - billing_test (Failed)\n",
                "\t  3 - slow_test (Timeout)\n",
                "Errors while running CTest\n",
            ),
            "",
        );
        assert!(ct_fail.known);
        assert_eq!(ct_fail.ran, 3);
        assert_eq!(ct_fail.failed, ["billing_test", "slow_test"]);
        assert!(!ct_fail.no_tests_matched);

        let ct_skip = tally(
            Kind::Ctest,
            concat!(
                "1/2 Test #1: linux_only .......................***Skipped   0.00 sec\n",
                "2/2 Test #2: math_test ........................   Passed    0.01 sec\n",
                "100% tests passed, 0 tests failed out of 2\n",
            ),
            "",
        );
        assert!(ct_skip.known);
        assert_eq!(ct_skip.ran, 1);
        assert_eq!(ct_skip.ignored, 1);
        assert!(ct_skip.names["*"].contains("linux_only"));

        let ct_zero = tally(
            Kind::Ctest,
            "Test project /tmp/build\nNo tests were found!!!\n",
            "",
        );
        assert!(ct_zero.known);
        assert!(ct_zero.no_tests_matched);

        let ct_err = tally(
            Kind::Ctest,
            "",
            "RegularExpression::compile(): Nested *?+.\nErrors while running CTest\n",
        );
        assert!(ct_err.errors >= 1);
        assert!(!ct_err.no_tests_matched);

        // 2. Scala sbt auto-detect, flag classification, facts, and tallies.
        let dir_s = tempfile::TempDir::new().unwrap();
        fs::write(
            dir_s.path().join("build.sbt"),
            "name := \"demo\"\nscalaVersion := \"3.4.2\"\n",
        )
        .unwrap();
        fs::create_dir_all(dir_s.path().join("src/test/scala/com/acme")).unwrap();
        fs::write(
            dir_s.path().join("src/test/scala/com/acme/TaxSpec.scala"),
            "package com.acme\nclass TaxSpec {\n  test(\"vat\") { assert(true) }\n}\n",
        )
        .unwrap();
        let root_s = dir_s.path().canonicalize().unwrap();
        let ws_s = Workspace {
            root: root_s.clone(),
            cwd: root_s.clone(),
            state: root_s.join(".justless"),
            origin: root_s.clone(),
        };
        let idx_s = Index::open(&ws_s).unwrap();
        let detected_s = detect(&ws_s, &idx_s, None).unwrap();
        assert_eq!(detected_s.len(), 1);
        assert_eq!(detected_s[0].kind, Kind::Sbt);
        assert_eq!(detected_s[0].base, ["sbt", "test"]);
        assert_eq!(report_dir(Kind::Sbt), Some("target/test-reports"));

        for cmd in [
            &["sbt", "test"][..],
            &["sbt", "--batch", "--no-colors", "test"][..],
            &["sbt", "-mem", "2048", "-J-Xmx2g", "clean", "test"][..],
        ] {
            let r = classify(&ws_s, &idx_s, "", &words(cmd));
            assert_eq!(r.kind, Kind::Sbt, "{cmd:?}");
            assert_eq!(r.selects, None, "{cmd:?}");
            assert_eq!(r.unknown, None, "{cmd:?}");
        }
        assert_eq!(
            sbt_test_task_index(&words(&["sbt", "--sbt-dir", "test", "clean", "test"])),
            Some(4)
        );

        for cmd in [
            &["sbt", "testOnly com.acme.TaxSpec"][..],
            &["sbt", "testQuick"][..],
            &["sbt", "core/test"][..],
            &["sbt", "-Dtest.only=TaxSpec", "test"][..],
        ] {
            let r = classify(&ws_s, &idx_s, "", &words(cmd));
            assert_eq!(r.kind, Kind::Sbt, "{cmd:?}");
            assert!(r.selects.is_some(), "{cmd:?} must keep Mode::Command");
        }

        for cmd in [
            &["sbt"][..],
            &["sbt", "~test"][..],
            &["sbt", "compile"][..],
            &["sbt", "--help"][..],
        ] {
            let r = classify(&ws_s, &idx_s, "", &words(cmd));
            assert!(r.unknown.is_some(), "{cmd:?} must be unknown");
        }

        // sbt tallies: passing, failing, no tests, compile error, Kind::Command auto-detect.
        let sbt_ok = tally(
            Kind::Sbt,
            concat!(
                "[info] TaxSpec:\n",
                "[info] - computes vat\n",
                "[info] Passed: Total 2, Failed 0, Errors 0, Passed 2\n",
                "[success] Total time: 1 s\n",
            ),
            "",
        );
        assert!(sbt_ok.known);
        assert_eq!(sbt_ok.ran, 2);
        assert!(sbt_ok.failed.is_empty());
        assert!(sbt_ok.names["*"].contains("TaxSpec"));
        assert!(!sbt_ok.no_tests_matched);

        let sbt_fail = tally(
            Kind::Sbt,
            concat!(
                "[info] com.acme.TaxSuite:\n",
                "[error] ==> X com.acme.TaxSuite.computes vat  0.01s\n",
                "[error] Failed: Total 2, Failed 1, Errors 0, Passed 1\n",
                "[error] Failed tests:\n",
                "[error] \tcom.acme.TaxSuite\n",
            ),
            "",
        );
        assert!(sbt_fail.known);
        assert_eq!(sbt_fail.ran, 2);
        assert!(sbt_fail.failed.iter().any(|f| f.contains("TaxSuite")));
        assert!(!sbt_fail.no_tests_matched);

        let sbt_zero = tally(
            Kind::Sbt,
            "[info] No tests to run for Test / testOnly\n[success] Total time: 0 s\n",
            "",
        );
        assert!(sbt_zero.known);
        assert!(sbt_zero.no_tests_matched);

        let sbt_err = tally(
            Kind::Sbt,
            "[error] src/main/scala/com/acme/Tax.scala:3:1: not found: value oops\n[error] (Compile / compileIncremental) Compilation failed\n",
            "",
        );
        assert!(sbt_err.errors >= 1);
        assert!(!sbt_err.no_tests_matched);

        let cmd_ctest = tally(
            Kind::Command,
            "1/1 Test #1: math_test ...   Passed    0.01 sec\n100% tests passed, 0 tests failed out of 1\n",
            "",
        );
        assert!(cmd_ctest.known && cmd_ctest.ran == 1);
        let cmd_sbt = tally(
            Kind::Command,
            "[info] Passed: Total 1, Failed 0, Errors 0, Passed 1\n",
            "",
        );
        assert!(cmd_sbt.known && cmd_sbt.ran == 1);
    }

    #[test]
    fn ctest_utf8_flag_never_panics_and_sbt_facts_scans_all_sbt_and_project_scala() {
        // 1. UTF-8 multi-byte short flag like `ctest -é` must never panic on byte-index slicing.
        assert!(ctest_special_arg("-é").is_none());
        assert!(ctest_special_arg("-🎉").is_none());
        let dir_c = tempfile::TempDir::new().unwrap();
        fs::write(
            dir_c.path().join("CMakeLists.txt"),
            "project(demo CXX)\nenable_testing()\nadd_test(NAME t COMMAND t)\n",
        )
        .unwrap();
        let root_c = dir_c.path().canonicalize().unwrap();
        let ws_c = Workspace {
            root: root_c.clone(),
            cwd: root_c.clone(),
            state: root_c.join(".justless"),
            origin: root_c.clone(),
        };
        let idx_c = Index::open(&ws_c).unwrap();
        let r_utf8 = classify(&ws_c, &idx_c, "", &words(&["ctest", "-é"]));
        assert_eq!(r_utf8.kind, Kind::Ctest);
        assert!(r_utf8.selects.is_some());

        // 2. Single-project `lazy val root = project in file(".")` is NOT double-counted as multi-project.
        assert_eq!(
            sbt_project_defs("lazy val root = project in file(\".\")\n"),
            1
        );
        assert_eq!(
            sbt_project_defs("lazy val core = project\nlazy val api = project.dependsOn(core)\n"),
            2
        );

        // 3. `sbt_facts` scans extra `*.sbt` files in `runner.root` AND `project/*.scala`.
        let make_sbt_ws = |extra_files: &[(&str, &str)]| {
            let dir = tempfile::TempDir::new().unwrap();
            fs::write(
                dir.path().join("build.sbt"),
                "name := \"demo\"\nscalaVersion := \"3.4.2\"\n",
            )
            .unwrap();
            fs::create_dir_all(dir.path().join("src/test/scala/com/acme")).unwrap();
            fs::write(
                dir.path().join("src/test/scala/com/acme/TaxSpec.scala"),
                "package com.acme\nclass TaxSpec { test(\"ok\") { assert(true) } }\n",
            )
            .unwrap();
            for (rel, body) in extra_files {
                let p = dir.path().join(rel);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(p, body).unwrap();
            }
            let root = dir.path().canonicalize().unwrap();
            let ws = Workspace {
                root: root.clone(),
                cwd: root.clone(),
                state: root.join(".justless"),
                origin: root.clone(),
            };
            let idx = Index::open(&ws).unwrap();
            (dir, ws, idx)
        };

        // Multi-project via `= project` split across `extra.sbt` or `project/Build.scala`.
        for (rel, body) in [
            (
                "projects.sbt",
                "lazy val core = project\nlazy val api = project\n",
            ),
            (
                "project/Build.scala",
                "object Build {\n  lazy val root = project.aggregate(core)\n}\n",
            ),
        ] {
            let (_dir, ws, idx) = make_sbt_ws(&[(rel, body)]);
            let r = classify(&ws, &idx, "", &words(&["sbt", "test"]));
            assert!(
                r.discovery.modules.is_some(),
                "{rel} should set discovery.modules: {:?}",
                r.discovery
            );
        }

        // Custom discovery settings in `tests.sbt` and `project/Settings.scala`.
        for (rel, body) in [
            (
                "tests.sbt",
                "Test / testOptions += Tests.Filter(_.endsWith(\"Fast\"))\n",
            ),
            (
                "project/Settings.scala",
                "object Settings {\n  val s = Seq(Test / unmanagedSourceDirectories += file(\"extra\"))\n}\n",
            ),
            (
                "project/TestConf.scala",
                "object TestConf { val x = IntegrationTest }\n",
            ),
        ] {
            let (_dir, ws, idx) = make_sbt_ws(&[(rel, body)]);
            let r = classify(&ws, &idx, "", &words(&["sbt", "test"]));
            assert!(
                r.discovery.custom.is_some(),
                "{rel} should set discovery.custom: {:?}",
                r.discovery
            );
        }

        // 4. Scala test supertype scanner & concrete-type detector (including UTF-8 escapes).
        let (sups, concrete) = scan_scala_type_declarations(concat!(
            "package com.acme\n",
            "class BillingVerify extends org.scalatest.flatspec.AnyFlatSpec with Matchers {\n",
            "  val s = \"\\é\"\n",
            "}\n",
            "object BillingChecks extends ZIOSpecDefault:\n",
            "  def spec = ???\n",
            "abstract class AbstractBase extends AnyWordSpec {}\n",
            "trait HelperTrait extends AnyFunSuiteLike\n",
            "package object billing {}\n",
        ));
        assert!(concrete);
        assert!(sups.contains("BillingVerify"), "{sups:?}");
        assert!(sups.contains("BillingChecks"), "{sups:?}");
        assert!(!sups.contains("AbstractBase"), "{sups:?}");
        assert!(!sups.contains("HelperTrait"), "{sups:?}");
        assert!(!has_concrete_scala_or_java_type(
            "package com.acme\ntrait OnlyHelper { def x = 1 }\nabstract class Base {}\npackage object p {}\n"
        ));
        assert!(has_concrete_scala_or_java_type(
            "package com.acme\nclass CustomVerify extends CompanyBase {}\n"
        ));
    }
}
