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

use crate::index::Index;
use crate::workspace::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Cargo,
    Nextest,
    Pytest,
    Jest,
    Vitest,
    Bun,
    #[serde(rename = "node-test")]
    NodeTest,
    Playwright,
    #[serde(rename = "deno-test")]
    DenoTest,
    #[serde(rename = "dart-test")]
    DartTest,
    Rspec,
    Go,
    Command,
}

impl Kind {
    const META: [(Self, &'static str, &'static str); 13] = [
        (Self::Cargo, "cargo", "cargo test"),
        (Self::Nextest, "cargo nextest", "cargo nextest"),
        (Self::Pytest, "pytest", "pytest"),
        (Self::Jest, "jest", "jest"),
        (Self::Vitest, "vitest", "vitest"),
        (Self::Bun, "bun test", "bun test"),
        (Self::NodeTest, "node --test", "node --test"),
        (Self::Playwright, "playwright", "playwright test"),
        (Self::DenoTest, "deno test", "deno test"),
        (Self::DartTest, "dart test", "dart test"),
        (Self::Rspec, "rspec", "rspec"),
        (Self::Go, "go", "go test"),
        (Self::Command, "command", ""),
    ];

    pub fn label(self) -> &'static str {
        Self::META.iter().find(|(k, _, _)| *k == self).unwrap().1
    }

    /// The run family and command label recorded for this runner's steps.
    pub fn family(self) -> &'static str {
        Self::META.iter().find(|(k, _, _)| *k == self).unwrap().2
    }

    /// What one selected unit is for this runner.
    pub fn unit(self) -> &'static str {
        if self.is_js() || self == Self::DartTest {
            "test file"
        } else if self == Self::Rspec {
            "spec file"
        } else {
            "test"
        }
    }

    pub fn is_cargo(self) -> bool {
        matches!(self, Self::Cargo | Self::Nextest)
    }

    pub fn is_js(self) -> bool {
        matches!(
            self,
            Self::Jest
                | Self::Vitest
                | Self::Bun
                | Self::NodeTest
                | Self::Playwright
                | Self::DenoTest
        )
    }
}

/// One runner and the directory it starts in.
pub(crate) struct Runner {
    pub kind: Kind,
    /// Workspace-relative directory, empty for the workspace root.
    pub root: String,
    /// The command that runs this runner's full suite.
    pub base: Vec<String>,
    /// Why the command cannot be narrowed: it already selects tests.
    pub selects: Option<String>,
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
}

impl Runner {
    fn new(kind: Kind, root: String, base: Vec<String>) -> Self {
        Self {
            kind,
            root,
            base,
            selects: None,
            unknown: None,
            error: None,
            cargo: None,
            cwd: None,
            python_files: Vec::new(),
            testpaths: Vec::new(),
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

/// Whether `file` is `directory` or lies below it. The empty directory holds everything.
pub(crate) fn under(file: &str, directory: &str) -> bool {
    directory.is_empty()
        || file == directory
        || file
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A shell-style pattern with `*` and `?`, as pytest's `python_files` uses.
pub(crate) fn wildcard(pattern: &str, text: &str) -> bool {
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
fn pytest_options(workspace: &Workspace, directory: &str) -> Option<PytestConfig> {
    let read = |name: &str| fs::read_to_string(workspace.root.join(directory).join(name)).ok();
    let ini = |name: &'static str, section: &str| {
        let text = read(name)?;
        let (files, paths) = ini_options(&text, section)?;
        let addopts = match ini_value(&text, section, "addopts") {
            Some(raw) => shlex::split(&raw),
            None => Some(Vec::new()),
        };
        Some((name, files, paths, addopts))
    };
    let (name, files, paths, addopts) = if read("pytest.ini").is_some() {
        ini("pytest.ini", "pytest")?
    } else if let Some(options) = read("pyproject.toml").and_then(|text| {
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
    }) {
        options
    } else if let Some(options) = ini("tox.ini", "pytest") {
        options
    } else {
        ini("setup.cfg", "tool:pytest")?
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
    Some(PytestConfig {
        files,
        paths,
        addopts,
        source: join_rel(directory, name),
    })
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
pub(crate) struct Cargo {
    pub packages: Vec<Package>,
    /// Packages the base command tests, by name.
    pub scope: BTreeSet<String>,
    /// Manifests of Cargo packages that are not members, such as fixtures.
    pub outside: Vec<String>,
    /// Workspace-relative manifest of the Cargo workspace root.
    pub root_manifest: String,
}

pub(crate) struct Package {
    /// The name as written in the manifest, which `-p` expects.
    pub name: String,
    pub dir: String,
    pub manifest: String,
    pub targets: Vec<Target>,
    /// Member packages this package depends on, of any dependency kind.
    pub depends: BTreeSet<String>,
    pub features: BTreeMap<String, Vec<String>>,
}

pub(crate) struct Target {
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
pub(crate) fn cargo_user_args(base: &[String]) -> Vec<String> {
    let words: Vec<&str> = base.iter().map(String::as_str).collect();
    let unwrapped = crate::filters::unwrap_tool(&words);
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
pub(crate) fn enabled_features(package: &Package, args: &[String]) -> Option<BTreeSet<String>> {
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
        let document = fs::read_to_string(workspace.root.join(&manifest))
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
pub(crate) fn detect(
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
    // Without configuration, only test files where pytest's own discovery from
    // the root would start count: at the root or in a top-level tests directory.
    // A stray script elsewhere, such as scripts/test_tool.py, is not a suite.
    if pytest_roots.is_empty()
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
        let Ok(text) = fs::read_to_string(workspace.root.join(file)) else {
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
        // Check scripts.test for explicit `bun test`, `node --test`, or `playwright test`.
        if let Some(script) = json["scripts"]["test"].as_str()
            && let Some(mut runner) = resolve_script(&directory, script, false).ok().flatten()
        {
            if runner.kind == Kind::Playwright
                && runner
                    .base
                    .first()
                    .is_some_and(|b| b.starts_with("node_modules/"))
            {
                runner.check_local_bin(&workspace.root);
            }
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

fn contains(workspace: &Workspace, file: &str, needle: &str) -> bool {
    fs::read_to_string(workspace.root.join(file)).is_ok_and(|text| text.contains(needle))
}

fn js_test_stem(file: &str) -> Option<&str> {
    const EXTS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs"];
    let name = basename(file);
    EXTS.iter().find_map(|ext| name.strip_suffix(ext))
}

/// Whether `file` matches Bun's default test file discovery conventions.
pub(crate) fn is_bun_test_file(file: &str) -> bool {
    js_test_stem(file).is_some_and(|stem| {
        stem.ends_with(".test")
            || stem.ends_with(".spec")
            || stem.ends_with("_test")
            || stem.ends_with("_spec")
    })
}

/// Whether `file` matches Node's `node --test` default discovery conventions.
pub(crate) fn is_node_test_file(file: &str) -> bool {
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
pub(crate) fn is_dot_test_or_spec_file(file: &str) -> bool {
    js_test_stem(file).is_some_and(|stem| stem.ends_with(".test") || stem.ends_with(".spec"))
}

/// Whether `file` matches Deno's default `deno test` discovery conventions
/// (`*_test.<ext>`, `*.test.<ext>`, or `test.<ext>`).
pub(crate) fn is_deno_test_file(file: &str) -> bool {
    js_test_stem(file)
        .is_some_and(|stem| stem == "test" || stem.ends_with("_test") || stem.ends_with(".test"))
}

/// Whether `file` is a Dart/Flutter test file under `<root>/test/` (`*_test.dart`).
pub(crate) fn is_dart_test_file(root: &str, file: &str) -> bool {
    under(file, root) && file.ends_with("_test.dart") && rel_to(file, root).starts_with("test/")
}

/// Whether `file` looks like a Dart/Flutter test file (`test/.../*_test.dart`).
pub(crate) fn is_dart_test_path(file: &str) -> bool {
    file.ends_with("_test.dart") && (file.starts_with("test/") || file.contains("/test/"))
}

/// Whether a `pubspec.yaml` declares a Flutter SDK dependency (`sdk: flutter`).
pub(crate) fn is_flutter_pubspec(workspace: &Workspace, pubspec: &str) -> bool {
    let Ok(text) = fs::read_to_string(workspace.root.join(pubspec)) else {
        return false;
    };
    text.lines().any(|raw| {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        line.strip_prefix("sdk:")
            .is_some_and(|rest| rest.trim().trim_matches(['"', '\'']) == "flutter")
    })
}

/// The runner behind a command the user gave after `--`.
fn classify(workspace: &Workspace, index: &Index, cwd: &str, command: &[String]) -> Runner {
    let all: Vec<&str> = command.iter().map(String::as_str).collect();
    let unwrapped = crate::filters::unwrap_tool(&all);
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
        ("go", ["test", tail @ ..]) => {
            Runner::with_selects(Kind::Go, cwd, base, scan_selects(tail, &GO_SPEC))
        }
        ("npm" | "pnpm" | "yarn", ["test"] | ["run", "test"] | ["t"])
        | ("bun", ["run", "test"] | ["t"]) => script_runner(workspace, cwd, program, base),
        _ => {
            let reason = crate::history::label(&all)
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
/// in it that narrows the suite keeps the command as given.
fn pytest_configure(workspace: &Workspace, runner: &mut Runner) {
    let mut directory = runner.root.clone();
    loop {
        if let Some(config) = pytest_options(workspace, &directory) {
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
    let unwrapped = crate::filters::unwrap_tool(&refs);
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
    let script = fs::read_to_string(workspace.root.join(cwd).join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|json| json["scripts"]["test"].as_str().map(str::to_owned));
    if let Some(script) = script.as_deref() {
        match resolve_script(cwd, script, true) {
            Ok(Some(runner)) => return runner,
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
pub(crate) struct Tally {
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
pub(crate) struct Failure {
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
pub(crate) fn tally(kind: Kind, stdout: &str, stderr: &str) -> Tally {
    let combined = || format!("{stdout}\n{stderr}");
    match kind {
        Kind::Cargo => cargo_tally(stdout, stderr),
        Kind::Nextest => nextest_tally(stdout, stderr),
        Kind::Pytest => pytest_tally(&combined()),
        Kind::Jest | Kind::Vitest => js_tally(&combined()),
        Kind::Bun => bun_tally(&combined()),
        Kind::NodeTest => node_test_tally(&combined()),
        Kind::Playwright => playwright_tally(&combined()),
        Kind::DenoTest => deno_tally(&combined()),
        Kind::DartTest => dart_tally(&combined()),
        Kind::Rspec => rspec_tally(&combined()),
        Kind::Go => go_tally(stdout),
        Kind::Command => {
            let both = combined();
            let parsers: [&dyn Fn() -> Tally; 11] = [
                &|| cargo_tally(stdout, stderr),
                &|| nextest_tally(stdout, stderr),
                &|| pytest_tally(stdout),
                &|| js_tally(&both),
                &|| bun_tally(&both),
                &|| node_test_tally(&both),
                &|| playwright_tally(&both),
                &|| deno_tally(&both),
                &|| dart_tally(&both),
                &|| rspec_tally(&both),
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
    const BOUNDARIES: &[&str] = &[
        "Summary [",
        "--- STDOUT:",
        "--- STDERR:",
        "PASS [",
        "FAIL [",
        "TIMEOUT [",
        "SKIP [",
        "FLAKY ",
    ];
    let mut tally = Tally::default();
    let mut seen = BTreeSet::<(String, String)>::new();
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
        for line in text.lines() {
            let trimmed = line.trim();
            if BOUNDARIES.iter().any(|p| trimmed.starts_with(p))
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
                lines.push(line.to_owned());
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
            if let Some((status, binary, name)) = parse_nextest_outcome(trimmed) {
                tally.known = true;
                if seen.insert((binary.to_owned(), name.to_owned())) {
                    if status == "SKIP" {
                        tally.ignored += 1;
                    } else {
                        tally.ran += 1;
                        if matches!(status, "FAIL" | "TIMEOUT") {
                            tally.failed.push(name.to_owned());
                            tally.failure(binary, name);
                        }
                        tally
                            .names
                            .entry(binary.to_owned())
                            .or_default()
                            .insert(name.to_owned());
                    }
                }
            }
        }
        finish_output(&mut tally, &mut output);
    }
    if saw_summary {
        tally.ran = tally.ran.max(summary_run);
        tally.ignored = tally.ignored.max(summary_skipped);
    }
    tally
}

fn parse_nextest_outcome(trimmed: &str) -> Option<(&'static str, &str, &str)> {
    let (status, after_bracket) = ["PASS", "FAIL", "TIMEOUT", "SKIP"]
        .into_iter()
        .find_map(|status| {
            let rest = trimmed.strip_prefix(status)?.strip_prefix(" [")?;
            Some((status, rest.split_once("] ")?.1))
        })
        .or_else(|| {
            let (_, rest) = trimmed.strip_prefix("FLAKY ")?.split_once('[')?;
            Some(("FLAKY", rest.split_once("] ")?.1))
        })?;
    let tail = strip_nextest_retry_prefix(after_bracket.trim_start());
    let (binary, name) = split_nextest_target_name(tail)?;
    Some((status, binary, name))
}

fn strip_nextest_retry_prefix(tail: &str) -> &str {
    tail.strip_prefix('(')
        .and_then(|s| s.split_once(") "))
        .filter(|(tries, _)| {
            tries.split_once('/').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
            })
        })
        .map_or(tail, |(_, rest)| rest.trim_start())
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
        .filter_map(|line| {
            let line = line.trim();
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
    let blocks = stdout
        .lines()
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
    for line in stdout.lines() {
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
    for line in stdout.lines() {
        let trimmed = line.trim_matches(['=', ' ']);
        if let Some(rest) = line.strip_prefix("ERROR: not found: ") {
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
            && [" passed", " failed", " error", " skipped", " deselected"]
                .iter()
                .any(|w| trimmed.contains(w))
        {
            tally.known = true;
            let passed = count_before(trimmed, "passed").unwrap_or(0);
            let failed = count_before(trimmed, "failed").unwrap_or(0);
            let errors = count_before_any(trimmed, &["errors", "error"]).unwrap_or(0);
            tally.ignored = count_before(trimmed, "skipped").unwrap_or(0);
            tally.ran = passed + failed + errors;
        } else if trimmed.starts_with("no tests ran") {
            tally.known = true;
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
    for line in stdout.lines() {
        let trimmed = line.trim();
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
        } else if trimmed.starts_with("--- SKIP: ") {
            tally.ignored += 1;
        }
    }
    tally
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
