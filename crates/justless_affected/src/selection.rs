//! Planning for `justless test --affected`: from the current Git changes to the
//! tests each runner should run, why each was chosen, and when the plan falls
//! back to a wider scope because the index cannot vouch for a subset.
//!
//! The plan is deterministic and runs nothing. `testrun` executes it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path};
use std::rc::Rc;

use anyhow::Result;
use serde::Serialize;

use crate::runners::{
    Cargo, Kind, Package, Runner, Target, cargo_user_args, enabled_features,
    has_concrete_scala_or_java_type, has_mocha_array_opt, holds_indexed_test, in_test_tree,
    is_bun_test_file, is_dart_test_file, is_dart_test_path, is_deno_test_file,
    is_dot_test_or_spec_file, is_minitest_file, is_mocha_helper_or_setup, is_node_test_file,
    mocha_collects, mocha_requires_file, nested_test_holders, polyglot_collects, strip_jsonc,
    test_classes, under,
};
use justless_core::workspace::{Location, Workspace};
use justless_graph::context::{Change, Since, changes, relationship};
use justless_graph::impact::{
    DartGraph, Dependent, Family, JsGraph, ModuleReach, RubyGraph, TypeGraph, Walk,
    config_reference, dart_convention_tests, defs_at_line, deno_convention_tests, file_dir,
    file_name, has_dir_segment, has_word, is_any_test_file, is_ident, is_js_file,
    is_polyglot_test_file, is_shared_dart_helper, is_shared_js_config_or_setup,
    is_shared_ruby_helper, join_rel, resolve_relative_path, rspec_subject_tests, walk,
};
use justless_graph::index::{Definition, Edge, Fingerprint, Index};
use justless_graph::map::{is_test_file, name};
use justless_syntax::doctests::{
    Docs, Group, doc_like, markdown_examples, may_hold_examples, spans_lines,
};
use justless_syntax::idl_graph::IdlLanguage;
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::Kind as EdgeKind;

/// Hops followed from each changed symbol. Deep enough to be complete in
/// practice; a walk that stops at a cap falls back instead of truncating.
const DEPTH: usize = 64;
/// A subset at or above this share of the indexed tests runs the full suite.
const TOO_BROAD_PERCENT: usize = 60;
/// Selected names past which name filters collapse to whole targets.
const MAX_NAMES: usize = 300;
/// Argument bytes past which name filters collapse to whole targets.
const MAX_ARGV_BYTES: usize = 32 * 1024;
/// Mention lines read per name before the search counts as capped.
const MAX_MENTIONS: usize = 4000;
/// Links shown in one test's evidence chain.
const CHAIN: usize = 12;

/// Trait methods called implicitly or everywhere. A change to one is traced
/// through its type, since its own name says little about who calls it.
const UBIQUITOUS: &[&str] = &[
    "new",
    "fmt",
    "from",
    "into",
    "default",
    "clone",
    "eq",
    "ne",
    "cmp",
    "partial_cmp",
    "hash",
    "drop",
    "deref",
    "deref_mut",
    "next",
    "as_ref",
    "borrow",
    "try_from",
    "from_str",
    "to_string",
    "add",
    "sub",
    "mul",
    "div",
    "neg",
    "index",
    "serialize",
    "deserialize",
    "__init__",
    "__str__",
    "__repr__",
    "__eq__",
    "toString",
    "constructor",
];

/// File names too common to stand for one file when mentioned alone.
const GENERIC_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "package.json",
    "pyproject.toml",
    "__init__.py",
    "conftest.py",
    "index.ts",
    "index.js",
    "index.tsx",
    "README.md",
    "settings.py",
    "config.json",
    "config.yaml",
    "config.toml",
    "pubspec.yaml",
    "deno.json",
    "deno.jsonc",
    "import_map.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "composer.json",
    "phpunit.xml",
    "mix.exs",
    "Package.swift",
    "BUILD",
    "BUILD.bazel",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "MODULE.bazel",
    "CMakeLists.txt",
    "CMakePresets.json",
    "CMakeUserPresets.json",
    "build.sbt",
];

const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "uv.lock",
    "poetry.lock",
    "Pipfile.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "deno.lock",
    "pubspec.lock",
    "Gemfile.lock",
    "go.sum",
    "composer.lock",
    "mix.lock",
    "Package.resolved",
    "packages.lock.json",
    "gradle.lockfile",
    "MODULE.bazel.lock",
];

pub use justless_core::workspace::TestSettings;

#[derive(Clone, Serialize)]
pub struct Reason {
    pub code: &'static str,
    pub message: String,
}

impl Reason {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Note {
    pub subject: String,
    pub detail: String,
}

impl Note {
    fn new(subject: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Tests reachable from the changes, labeled as a subset.
    Subset,
    /// A subset kept although a fallback reason applied (`--no-fallback`).
    LowConfidence,
    /// The runner's full suite.
    Full,
    /// Changed code compiles; no test reaches it.
    BuildOnly,
    /// No change reaches this runner.
    Nothing,
    /// The command already selects its tests and runs unchanged.
    Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepKind {
    /// Whole packages.
    Package,
    /// Named tests in chosen targets.
    Filtered,
    /// Whole targets that cannot be filtered by name.
    Unfiltered,
    /// Documentation examples of reached items.
    Doctests,
    /// Compile only.
    Build,
    /// The base command unchanged.
    Full,
}

#[derive(Serialize)]
pub struct Step {
    pub kind: StepKind,
    pub argv: Vec<String>,
    /// Selected test names per target key, checked against what ran.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, Vec<String>>,
    /// How to run each target key in full when its names did not all run.
    #[serde(skip)]
    pub widen: BTreeMap<String, Vec<String>>,
    /// The targets a build-only step compiles, as `reports --example weekly`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub built: Vec<String>,
    /// A doctest step's name filters, each of which must match a doctest.
    #[serde(skip)]
    pub filters: Vec<String>,
}

impl Step {
    fn new(kind: StepKind, argv: Vec<String>) -> Self {
        Self {
            kind,
            argv,
            names: BTreeMap::new(),
            widen: BTreeMap::new(),
            built: Vec::new(),
            filters: Vec::new(),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Selected {
    pub id: String,
    pub target: String,
    pub confidence: &'static str,
    pub why: String,
}

#[derive(Serialize)]
pub struct RunnerPlan {
    pub runner: Kind,
    pub root: String,
    /// Workspace-relative directory the steps run in.
    pub cwd: String,
    pub base: Vec<String>,
    pub mode: Mode,
    pub reasons: Vec<Reason>,
    pub unit: &'static str,
    pub indexed: usize,
    pub selected: usize,
    /// Test targets with a selected test, and test targets in scope (Cargo).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub targets: Option<(usize, usize)>,
    pub steps: Vec<Step>,
    pub tests: Vec<Selected>,
    pub skipped: Vec<Note>,
}

#[derive(Serialize)]
pub struct Plan {
    pub version: u32,
    /// `HEAD 3f2c1ab`, `main (merge-base 3f2c1ab)` with `--base`, or why
    /// there is no base.
    pub base: String,
    /// What a clean tree means and how to test a branch instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub changes: Vec<Note>,
    pub seeds: Vec<Note>,
    pub ignored: Vec<Note>,
    pub runners: Vec<RunnerPlan>,
}

impl Plan {
    pub fn changed_files(&self) -> usize {
        self.changes.len()
    }
}

/// How one starting symbol reaches tests.
struct Hit {
    hops: usize,
    possible: bool,
    why: String,
}

impl Hit {
    fn direct(why: String) -> Self {
        Self {
            hops: 1,
            possible: false,
            why,
        }
    }
}

/// Per-member reachability check required before a Rust `module` seed can vouch
/// for a subset without falling back.
struct ModuleMemberCheck {
    id: usize,
    tests: BTreeMap<usize, bool>,
    files: BTreeMap<String, bool>,
}

struct Seed {
    /// The changed or otherwise affected definition.
    id: usize,
    /// Where the change is, for evidence.
    origin: String,
    /// Test definitions reached.
    tests: BTreeMap<usize, Hit>,
    /// Test-convention files reached at file scope, such as by an import.
    files: BTreeMap<String, Hit>,
    /// Non-test definitions reached, with their distance.
    dependents: BTreeMap<usize, usize>,
    /// Non-test definitions reached through at least one non-inferred link.
    exact_dependents: BTreeSet<usize>,
    /// Whether the walk stopped at a cap.
    capped: Option<String>,
    /// The definition did not exist at the base revision.
    new: bool,
    /// A new definition whose name appears nowhere outside itself.
    unused: bool,
    /// Whether the seed itself is a code change the per-symbol rules apply to.
    rules: bool,
    /// True when this seed is a `#[cfg(test)]` Rust module containing at least
    /// one `#[test]` definition (inline or file-backed).
    cfg_test_container: bool,
    /// Member-level reachability checks required before a Rust `module` seed
    /// can vouch for a subset (non-seeded production members of a file-backed
    /// `mod foo;`, or externally referenced helpers in a `#[cfg(test)]` module).
    module_checks: Vec<ModuleMemberCheck>,
    /// Module-level conservative fallback reason (e.g. modified `#[path = ...]`
    /// or external `pub use` re-exports on a modified file-backed `mod foo;`).
    module_fallback: Option<Reason>,
}

impl Seed {
    fn new(id: usize, origin: String) -> Self {
        Self {
            id,
            origin,
            tests: BTreeMap::new(),
            files: BTreeMap::new(),
            dependents: BTreeMap::new(),
            exact_dependents: BTreeSet::new(),
            capped: None,
            new: false,
            unused: false,
            rules: true,
            cfg_test_container: false,
            module_checks: Vec::new(),
            module_fallback: None,
        }
    }
}

fn insert_better_hit<K: Ord>(map: &mut BTreeMap<K, Hit>, key: K, hit: Hit) {
    let entry = map.entry(key).or_insert_with(|| Hit {
        hops: hit.hops,
        possible: hit.possible,
        why: String::new(),
    });
    if entry.why.is_empty() || (hit.possible, hit.hops) < (entry.possible, entry.hops) {
        *entry = hit;
    }
}

fn insert_better_hit_ref<'a, K: Ord>(map: &mut BTreeMap<K, &'a Hit>, key: K, hit: &'a Hit) {
    let entry = map.entry(key).or_insert(hit);
    if (hit.possible, hit.hops) < (entry.possible, entry.hops) {
        *entry = hit;
    }
}

fn record_direct_hits(
    map: &mut BTreeMap<String, Hit>,
    hits: impl IntoIterator<Item = (String, String)>,
) {
    for (file, why) in hits {
        insert_better_hit(map, file, Hit::direct(why));
    }
}

fn record_module_hits(map: &mut BTreeMap<String, Hit>, reach: ModuleReach) {
    record_direct_hits(
        map,
        reach.test_files.into_iter().map(|(f, (_, why))| (f, why)),
    );
}

fn seed_matching_files(
    definitions: &[Definition],
    seed: &Seed,
    pred: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut files = Vec::new();
    let mut seen = HashSet::<&str>::new();
    for id in std::iter::once(seed.id).chain(seed.dependents.keys().copied()) {
        let file = &definitions[id].location.file;
        if pred(file) && seen.insert(file.as_str()) {
            files.push(file.clone());
        }
    }
    files
}

fn build_globs(root: &Path, patterns: &[String]) -> Option<ignore::gitignore::Gitignore> {
    if patterns.is_empty() {
        return None;
    }
    let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
    for pattern in patterns {
        let _ = builder.add_line(None, pattern);
    }
    builder.build().ok()
}

fn sort_dedup_notes(notes: &mut Vec<Note>) {
    notes.sort_by(|a, b| (&a.subject, &a.detail).cmp(&(&b.subject, &b.detail)));
    notes.dedup_by(|a, b| a.subject == b.subject && a.detail == b.detail);
}

fn push_package_flags(
    flags: &mut Vec<String>,
    packages: impl IntoIterator<Item = impl AsRef<str>>,
) {
    for package in packages {
        flags.push("-p".into());
        flags.push(package.as_ref().to_owned());
    }
}

fn walk_capped(walk: &Walk) -> bool {
    walk.full || !walk.fanned.is_empty() || walk.beyond > 0
}

/// Text of indexed files, and the documentation of Rust files, read once.
struct Texts<'a> {
    workspace: &'a Workspace,
    cache: BTreeMap<String, Option<String>>,
    docs: BTreeMap<String, Option<Rc<Docs>>>,
    /// Byte offsets where each line of a file starts.
    starts: BTreeMap<String, Option<Vec<usize>>>,
    /// Whether a file may hold doc lines that do not look like docs.
    spans: BTreeMap<String, bool>,
    /// Whether a file may hold an example rustdoc runs.
    examples: BTreeMap<String, bool>,
}

impl<'a> Texts<'a> {
    fn new(workspace: &'a Workspace) -> Self {
        Self {
            workspace,
            cache: BTreeMap::new(),
            docs: BTreeMap::new(),
            starts: BTreeMap::new(),
            spans: BTreeMap::new(),
            examples: BTreeMap::new(),
        }
    }

    /// [`may_hold_examples`] of a file, read once.
    fn may_hold_examples(&mut self, file: &str) -> bool {
        if let Some(&examples) = self.examples.get(file) {
            return examples;
        }
        let examples = self.get(file).is_some_and(may_hold_examples);
        self.examples.insert(file.to_owned(), examples);
        examples
    }

    /// [`spans_lines`] of a file, read once.
    fn spans_lines(&mut self, file: &str) -> bool {
        if let Some(&spans) = self.spans.get(file) {
            return spans;
        }
        let spans = self.get(file).is_some_and(spans_lines);
        self.spans.insert(file.to_owned(), spans);
        spans
    }

    fn docs(&mut self, file: &str) -> Option<Rc<Docs>> {
        if !self.docs.contains_key(file) {
            let docs = self.get(file).map(|text| Rc::new(Docs::read(text)));
            self.docs.insert(file.to_owned(), docs);
        }
        self.docs[file].clone()
    }

    fn ensure_starts(&mut self, file: &str) {
        if !self.starts.contains_key(file) {
            let starts = self.get(file).map(|text| {
                std::iter::once(0)
                    .chain(
                        text.match_indices('\n')
                            .map(|(at, _)| at + 1)
                            .filter(|&start| start < text.len()),
                    )
                    .collect()
            });
            self.starts.insert(file.to_owned(), starts);
        }
    }

    /// Line `line` of `file`, as `str::lines` numbers it. Where each line
    /// starts is found once per file, since the name nets ask for thousands.
    fn line(&mut self, file: &str, line: usize) -> Option<&str> {
        let at = line.checked_sub(1)?;
        self.ensure_starts(file);
        let start = *self.starts[file].as_ref()?.get(at)?;
        let text = self.cache[file].as_deref()?;
        let rest = &text[start..];
        let end = rest.find('\n');
        let mut line = &rest[..end.unwrap_or(rest.len())];
        if end.is_some() {
            line = line.strip_suffix('\r').unwrap_or(line);
        }
        Some(line)
    }

    /// Byte slice covering 1-based lines `start..=end` of `file`.
    fn line_range(&mut self, file: &str, start: usize, end: usize) -> Option<&str> {
        let first = start.checked_sub(1)?;
        let last = end.checked_sub(1)?;
        if first > last {
            return None;
        }
        self.ensure_starts(file);
        let starts = self.starts[file].as_ref()?;
        let text = self.cache[file].as_deref()?;
        let byte_start = *starts.get(first)?;
        let byte_end = starts.get(last + 1).copied().unwrap_or(text.len());
        text.get(byte_start..byte_end)
    }

    fn get(&mut self, file: &str) -> Option<&str> {
        if !self.cache.contains_key(file) {
            let text = self
                .workspace
                .source_path(file)
                .ok()
                .and_then(|path| justless_core::text::read_regular_to_string(&path).ok());
            self.cache.insert(file.to_owned(), text);
        }
        self.cache[file].as_deref()
    }
}

/// Names a line gives `word` with `as`, such as `cost` in
/// `pub use inner::price as cost;`. Casts to primitive types and `_` are not
/// names.
fn aliases(line: &str, word: &str) -> Vec<String> {
    const PRIMITIVE: &[&str] = &[
        "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
        "f32", "f64", "bool", "char", "str", "_",
    ];
    let mut found = Vec::new();
    for (at, _) in line.match_indices(word) {
        let end = at + word.len();
        // `<T as Trait>` names a trait, not another name for `T`.
        if line[..at].chars().next_back().is_some_and(is_ident)
            || line[end..].chars().next().is_some_and(is_ident)
            || line[..at].trim_end().ends_with('<')
        {
            continue;
        }
        let rest = line[end..].trim_start();
        let Some(rest) = rest.strip_prefix("as") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("r#").unwrap_or(rest);
        let name: String = rest.chars().take_while(|&c| is_ident(c)).collect();
        if !name.is_empty() && !PRIMITIVE.contains(&name.as_str()) && name != word {
            found.push(name);
        }
    }
    found
}

/// Lines of indexed files that contain `needle`, as a whole identifier when
/// `word`. Returns `None` past the cap.
fn find(
    index: &Index,
    texts: &mut Texts,
    needle: &str,
    word: bool,
) -> Option<Vec<(String, usize)>> {
    let fingerprint = Fingerprint::new(needle);
    let mut found = Vec::new();
    let files: Vec<String> = index
        .fingerprints
        .iter()
        .filter(|(_, candidate)| candidate.includes(fingerprint))
        .map(|(file, _)| file.clone())
        .collect();
    for file in files {
        let Some(text) = texts.get(&file) else {
            continue;
        };
        if !text.contains(needle) {
            continue;
        }
        for (offset, line) in text.lines().enumerate() {
            if if word {
                has_word(line, needle)
            } else {
                line.contains(needle)
            } {
                found.push((file.clone(), offset + 1));
                if found.len() > MAX_MENTIONS {
                    return None;
                }
            }
        }
    }
    Some(found)
}

/// The innermost definition at a line, preferring anything over a file or module node.
fn enclosing(index: &Index, file: &str, line: usize) -> Option<usize> {
    let ids = defs_at_line(index, file, line);
    ids.iter()
        .copied()
        .find(|&id| !matches!(index.definitions[id].kind.as_str(), "file" | "module"))
        .or_else(|| ids.first().copied())
}

/// The file node of a Vue, Svelte or Astro component, which is what other
/// code imports.
fn component(index: &Index, file: &str) -> Option<usize> {
    if !matches!(
        index.grammar(file),
        Some(Grammar::Vue | Grammar::Svelte | Grammar::Astro)
    ) {
        return None;
    }
    defs_at_line(index, file, 1)
        .into_iter()
        .find(|&found| index.definitions[found].kind == "file")
}

/// The components a walk reached inside, such as a function in a component's
/// script that calls the change: each file node with whether only inferred
/// links reached it and what did. A component is imported whole, so its
/// importers depend on the change too.
fn components_reached(index: &Index, reached: &Walk) -> BTreeMap<usize, (bool, String)> {
    let mut found = BTreeMap::<usize, (bool, String)>::new();
    for reach in reached.levels.iter().flatten() {
        let (file, what) = match reach.dependent {
            Dependent::Symbol(id) => {
                let definition = &index.definitions[id];
                (definition.location.file.as_str(), name(definition))
            }
            Dependent::Scope(file) => (file, "top-level code"),
        };
        let Some(node) = component(index, file) else {
            continue;
        };
        if reach.dependent == Dependent::Symbol(node) {
            // The walk goes on from the file node itself.
            continue;
        }
        let entry = found
            .entry(node)
            .or_insert_with(|| (true, format!("{what} in {file} depends on the change")));
        if !reach.possible && entry.0 {
            *entry = (false, format!("{what} in {file} depends on the change"));
        }
    }
    found
}

/// The enclosing test definition at a line, if any.
fn enclosing_test(index: &Index, file: &str, line: usize) -> Option<usize> {
    defs_at_line(index, file, line)
        .into_iter()
        .find(|&id| index.definitions[id].test)
}

/// A file's language as `map` names it from the file name, except that a `.m`
/// file is Objective-C only when the index parsed it as that, from the markers
/// in its text: MATLAB and Octave use `.m` too. A `.m` file the index does not
/// hold, such as a deleted one, has no language and counts as data.
fn language(index: &Index, file: &str) -> Option<&'static str> {
    if let Some(idl) = index.idl_language(file) {
        return Some(idl.name());
    }
    match justless_graph::map::language(file)? {
        "Objective-C" if index.grammar(file) != Some(Grammar::ObjectiveC) => None,
        other => Some(other),
    }
}

/// Whether `file` is an API/IDL/SQL schema contract file (OpenAPI, AsyncAPI,
/// Protobuf, GraphQL, Prisma, or SQL).
fn is_schema_file(index: &Index, file: &str) -> bool {
    index.idl_language(file).is_some()
        || IdlLanguage::for_file(file).is_some()
        || index.grammar(file) == Some(Grammar::Sql)
        || Grammar::for_file(file) == Some(Grammar::Sql)
}

/// Whether `file` is a database migration file or global schema dump that can
/// alter every test in the suite.
fn is_schema_migration_file(file: &str) -> bool {
    file == "db/schema.rb"
        || file.ends_with("/db/schema.rb")
        || file == "db/structure.sql"
        || file.ends_with("/db/structure.sql")
        || has_dir_segment(file, "migrations/")
        || has_dir_segment(file, "migration/")
        || has_dir_segment(file, "migrate/")
        || has_dir_segment(file, "alembic/versions/")
        || has_dir_segment(file, "flyway/")
        || has_dir_segment(file, "liquibase/")
}

/// Whether `file` configures schema code generation or database migrations.
fn is_schema_codegen_config(file: &str) -> bool {
    let name = file_name(file);
    matches!(
        name,
        "buf.gen.yaml"
            | "buf.gen.yml"
            | "buf.yaml"
            | "buf.yml"
            | "buf.work.yaml"
            | "buf.work.yml"
            | "buf.lock"
            | "codegen.yml"
            | "codegen.yaml"
            | "codegen.ts"
            | "codegen.js"
            | "codegen.mjs"
            | "codegen.cjs"
            | "codegen.json"
            | "sqlc.yaml"
            | "sqlc.yml"
            | "sqlc.json"
            | "diesel.toml"
            | "sqlx-data.json"
            | "alembic.ini"
            | "flyway.conf"
            | "liquibase.properties"
            | ".graphqlrc"
    ) || name.starts_with("graphql.config.")
        || name.starts_with(".graphqlrc.")
        || name.starts_with("drizzle.config.")
        || name.starts_with("prisma.config.")
        || name.starts_with("orval.config.")
        || name.starts_with("openapi-ts.config.")
        || name.starts_with("openapi-generator-config.")
        || has_dir_segment(file, ".sqlx/")
}

/// Whether a Prisma schema text defines any top-level `generator <name> { ... }`
/// block (which runs `prisma generate` codegen).
fn prisma_has_generator_block(text: &str) -> bool {
    let mut in_block_comment = false;
    let mut brace_depth = 0usize;
    let mut pending_generator = false;

    for raw in text.lines() {
        let cleaned = strip_c_like_line_comments(raw, &mut in_block_comment);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if pending_generator {
            if trimmed.starts_with('{') {
                return true;
            }
            pending_generator = false;
        }
        if brace_depth == 0
            && let Some(rest) = trimmed.strip_prefix("generator")
            && rest.starts_with(char::is_whitespace)
        {
            let rest = rest.trim_start();
            let name_len = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            if name_len > 0 {
                let after = rest[name_len..].trim_start();
                if after.starts_with('{') {
                    return true;
                }
                if after.is_empty() {
                    pending_generator = true;
                }
            }
        }
        for ch in trimmed.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    false
}

/// Whether `package.json` at `rel` declares `prisma` or `@prisma/client` in any
/// dependency section.
fn package_json_has_prisma(workspace: &Workspace, rel: &str) -> bool {
    let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(rel)) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ]
    .into_iter()
    .any(|section| {
        json.get(section)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|deps| deps.contains_key("prisma") || deps.contains_key("@prisma/client"))
    })
}

/// Returns a repo-level build script or schema codegen config that could
/// compile or generate code from `schema_file`, requiring a conservative
/// full-suite fallback.
fn repo_schema_codegen_config(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    schema_file: &str,
) -> Option<String> {
    if runner.kind.is_cargo() {
        if let Some(cargo) = &runner.cargo {
            let mut active = BTreeSet::new();
            for pkg in &cargo.scope {
                active.extend(cargo.closure(pkg));
            }
            for pkg in &cargo.packages {
                if !active.contains(&pkg.name) {
                    continue;
                }
                if let Some(build_target) = pkg.targets.iter().find(|t| t.kind == "custom-build") {
                    return Some(build_target.src.clone());
                }
                let build_rs = join_rel(&pkg.dir, "build.rs");
                if index.files.contains_key(&build_rs) || workspace.root.join(&build_rs).is_file() {
                    return Some(build_rs);
                }
            }
        }
        let root_build_rs = join_rel(&runner.root, "build.rs");
        if index.files.contains_key(&root_build_rs) || workspace.root.join(&root_build_rs).is_file()
        {
            return Some(root_build_rs);
        }
    }

    let idl = index
        .idl_language(schema_file)
        .or_else(|| IdlLanguage::for_file(schema_file));
    let is_sql = index.grammar(schema_file) == Some(Grammar::Sql)
        || Grammar::for_file(schema_file) == Some(Grammar::Sql);

    if idl == Some(IdlLanguage::Prisma) {
        let mut prisma_candidates = Vec::<String>::new();
        let mut push_unique = |cand: String| {
            if !prisma_candidates.contains(&cand) {
                prisma_candidates.push(cand);
            }
        };
        push_unique(schema_file.to_owned());
        for f in index.files.keys() {
            if IdlLanguage::for_file(f) == Some(IdlLanguage::Prisma) {
                push_unique(f.clone());
            }
        }
        for base_dir in [runner.root.as_str(), ""] {
            for rel in ["prisma/schema.prisma", "schema.prisma"] {
                push_unique(join_rel(base_dir, rel));
            }
        }
        for cand in prisma_candidates {
            if let Ok(text) =
                justless_core::text::read_regular_to_string(&workspace.root.join(&cand))
                && prisma_has_generator_block(&text)
            {
                return Some(cand);
            }
        }

        let mut pkg_candidates = Vec::<String>::new();
        for base_dir in [runner.root.as_str(), ""] {
            let rel = join_rel(base_dir, "package.json");
            if !pkg_candidates.contains(&rel) {
                pkg_candidates.push(rel);
            }
        }
        if runner.kind.is_js() || runner.contains(schema_file) {
            let mut dir = file_dir(schema_file);
            loop {
                let rel = join_rel(dir, "package.json");
                if !pkg_candidates.contains(&rel) {
                    pkg_candidates.push(rel);
                }
                if dir.is_empty() {
                    break;
                }
                dir = file_dir(dir);
            }
        }
        for pkg_json in pkg_candidates {
            if package_json_has_prisma(workspace, &pkg_json) {
                return Some(pkg_json);
            }
        }
    }

    let matches_codegen = |candidate: &str| -> bool {
        let name = file_name(candidate);
        match idl {
            Some(IdlLanguage::Protobuf) => matches!(name, "buf.gen.yaml" | "buf.gen.yml"),
            Some(IdlLanguage::GraphQl) => matches!(
                name,
                "codegen.yml"
                    | "codegen.yaml"
                    | "codegen.ts"
                    | "codegen.js"
                    | "codegen.mjs"
                    | "codegen.cjs"
                    | "codegen.json"
            ),
            Some(IdlLanguage::Prisma) => name.starts_with("prisma.config."),
            Some(IdlLanguage::OpenApi) => {
                name.starts_with("orval.config.")
                    || name.starts_with("openapi-ts.config.")
                    || name.starts_with("openapi-generator-config.")
            }
            _ if is_sql => matches!(name, "sqlc.yaml" | "sqlc.yml" | "sqlc.json" | "diesel.toml"),
            _ => false,
        }
    };

    if let Some(found) = index.files.keys().find(|f| matches_codegen(f)) {
        return Some(found.clone());
    }
    let root_candidates: &[&str] = match idl {
        Some(IdlLanguage::Protobuf) => &["buf.gen.yaml", "buf.gen.yml"],
        Some(IdlLanguage::GraphQl) => &[
            "codegen.yml",
            "codegen.yaml",
            "codegen.ts",
            "codegen.js",
            "codegen.mjs",
            "codegen.cjs",
            "codegen.json",
        ],
        Some(IdlLanguage::Prisma) => &[
            "prisma.config.ts",
            "prisma.config.js",
            "prisma.config.mjs",
            "prisma.config.cjs",
        ],
        Some(IdlLanguage::OpenApi) => &[
            "orval.config.ts",
            "orval.config.js",
            "orval.config.mjs",
            "openapi-ts.config.ts",
            "openapi-ts.config.js",
            "openapi-generator-config.json",
            "openapi-generator-config.yaml",
            "openapi-generator-config.yml",
        ],
        _ if is_sql => &["sqlc.yaml", "sqlc.yml", "sqlc.json", "diesel.toml"],
        _ => &[],
    };
    for name in root_candidates {
        for base_dir in [runner.root.as_str(), ""] {
            let rel = join_rel(base_dir, name);
            if workspace.root.join(&rel).is_file() {
                return Some(rel);
            }
        }
    }
    None
}

/// Checks conservatively whether any non-schema indexed code file under the
/// runner's scope loads or embeds `schema_file` dynamically at runtime (e.g.
/// `include_str!`, `fs::read_to_string`, `open(...)`, `readFileSync`,
/// `os.ReadFile`, `//go:embed`, or a global test helper fixture).
fn schema_runtime_read(
    index: &Index,
    texts: &mut Texts,
    runner: &Runner,
    schema_file: &str,
) -> Option<(String, usize)> {
    let base_name = file_name(schema_file);
    if base_name.len() < 3 {
        return None;
    }
    let suffix_match = format!("/{base_name}");
    let lines = find(index, texts, base_name, false)?;
    for (path, line_no) in lines {
        if path == schema_file
            || is_schema_file(index, &path)
            || inert(&path)
            || (!runner.contains(&path) && path.contains('/'))
        {
            continue;
        }
        let Some(text) = texts.line(&path, line_no) else {
            continue;
        };
        let trimmed = text.trim_start();
        if let Some(rest) = trimmed.strip_prefix("//go:embed") {
            let hits = rest.split_whitespace().any(|tok| {
                tok == schema_file
                    || tok == base_name
                    || tok.ends_with(&suffix_match)
                    || resolve(&path, tok).as_deref() == Some(schema_file)
            });
            if hits {
                return Some((path, line_no));
            }
            continue;
        }
        if comment_only(text) || doc_line(text) {
            continue;
        }
        let literal_hit = literals(text).into_iter().any(|lit| {
            lit == schema_file
                || lit == base_name
                || lit.ends_with(&suffix_match)
                || resolve(&path, &lit).as_deref() == Some(schema_file)
        });
        if literal_hit {
            return Some((path, line_no));
        }
    }
    None
}

/// If `method_id` is a Rust method declared inside a local `trait` block,
/// returns the enclosing trait's definition id.
fn parent_rust_trait(index: &Index, method_id: usize) -> Option<usize> {
    let def = index.definitions.get(method_id)?;
    if def.kind != "method" || !def.location.file.ends_with(".rs") {
        return None;
    }
    let (prefix, _) = def.qualified.rsplit_once("::")?;
    index.at(&def.location).into_iter().find(|&tid| {
        if tid == method_id {
            return false;
        }
        let tdef = &index.definitions[tid];
        tdef.kind == "trait"
            && tdef.qualified == prefix
            && tdef.location.start <= def.location.start
            && def.location.end <= tdef.location.end
    })
}

/// True when `edge` is a Rust trait-dispatch edge emitted by the index from a
/// local trait method (`Trait::m`) to a concrete `impl Trait for Type` method
/// (`Type::m`).
fn is_rust_trait_dispatch_edge(index: &Index, edge: &Edge) -> bool {
    if edge.kind != EdgeKind::Method || !edge.inferred {
        return false;
    }
    let Some(from_id) = edge.from else {
        return false;
    };
    if from_id == edge.to {
        return false;
    }
    let Some(from_def) = index.definitions.get(from_id) else {
        return false;
    };
    let Some(to_def) = index.definitions.get(edge.to) else {
        return false;
    };
    if from_def.kind != "method"
        || to_def.kind != "method"
        || edge.location.file != to_def.location.file
        || edge.location.start != to_def.declaration
        || edge.location.end != to_def.declaration
    {
        return false;
    }
    if from_def.qualified.rsplit("::").next() != to_def.qualified.rsplit("::").next() {
        return false;
    }
    parent_rust_trait(index, from_id).is_some() && parent_rust_trait(index, edge.to).is_none()
}

fn is_file_based_route_handler(def: &Definition) -> bool {
    justless_syntax::polyglot::nextjs_route_path(&def.location.file).is_some()
        && matches!(
            short(def),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
        )
}

/// A language, with JavaScript, its typed dialects and the Vue, Svelte and
/// Astro components that import it as one.
fn language_family(index: &Index, file: &str) -> Option<&'static str> {
    if is_js_file(file) {
        return Some("JavaScript");
    }
    language(index, file)
}

fn short(definition: &Definition) -> &str {
    let name = name(definition);
    name.rsplit("::")
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name)
}

fn git_text(workspace: &Workspace, args: &[&str]) -> Option<String> {
    let output = workspace.git(args).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Definition names and kinds in a file's text, by the same parser `read` uses
/// (plus the zero-dep IDL/OpenAPI/AsyncAPI parser for schema files).
fn symbols(file: &str, text: String) -> Option<BTreeSet<(String, String)>> {
    if let Some(idl) = IdlLanguage::detect(file, &text) {
        let facts = justless_syntax::idl_graph::parse(idl, &text);
        return Some(
            facts
                .definitions
                .into_iter()
                .filter(|def| !matches!(def.kind.as_str(), "import" | "file" | "module"))
                .map(|def| {
                    let last = def.path.rsplit("::").next().unwrap_or(&def.path).to_owned();
                    (
                        last.rsplit('.').next().unwrap_or(&last).to_owned(),
                        def.kind,
                    )
                })
                .collect(),
        );
    }
    let mut snapshot = justless_syntax::snapshot::Snapshot::from_text(file, text);
    snapshot.index(file).ok()?;
    Some(
        snapshot
            .symbols()
            .into_iter()
            .filter(|(_, kind, _, _)| {
                !matches!(kind.as_str(), "import" | "file" | "module" | "section")
            })
            .map(|(name, kind, _, _)| {
                let last = name.rsplit("::").next().unwrap_or(&name).to_owned();
                (last.rsplit('.').next().unwrap_or(&last).to_owned(), kind)
            })
            .collect(),
    )
}

/// Words on changed lines that could name something, for changes outside any definition.
fn tokens(lines: &[&str]) -> BTreeSet<String> {
    const SKIP: &[&str] = &[
        "use", "mod", "pub", "crate", "self", "super", "as", "impl", "fn", "let", "mut", "const",
        "static", "struct", "enum", "trait", "type", "where", "for", "in", "if", "else", "match",
        "return", "true", "false", "None", "Some", "Ok", "Err", "import", "from", "def", "class",
        "export", "default", "require", "package", "func", "var", "std", "core", "alloc", "async",
        "await", "and", "not", "the", "Self", "extern",
    ];
    let mut found = BTreeSet::new();
    for line in lines {
        let line = line.trim();
        if line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
            || line.starts_with("#[")
            || line.starts_with("#![")
            || (line.starts_with('#') && !line.starts_with("#include"))
            || line.starts_with("--")
        {
            continue;
        }
        for word in line.split(|c: char| !is_ident(c)) {
            if word.len() >= 3
                && !word.starts_with(|c: char| c.is_ascii_digit())
                && !SKIP.contains(&word)
            {
                found.insert(word.to_owned());
            }
        }
    }
    found
}

/// Files that change no test's behavior unless something mentions them.
fn inert(file: &str) -> bool {
    let name = file_name(file);
    let upper = name.to_ascii_uppercase();
    let documentation = [".md", ".rst", ".txt", ".adoc"]
        .iter()
        .any(|extension| name.ends_with(extension))
        && (!file.contains('/') || has_dir_segment(file, "docs/"));
    documentation
        || [
            "README",
            "CHANGELOG",
            "LICENSE",
            "CONTRIBUTING",
            "AUTHORS",
            "NOTICE",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || matches!(
            name,
            ".gitignore"
                | ".editorconfig"
                | ".justlessignore"
                | ".justless.toml"
                | ".gitattributes"
                | ".mailmap"
                | "AGENTS.md"
                | "CLAUDE.md"
                | "GEMINI.md"
        )
        || file.starts_with(".github/")
        || file.starts_with(".justless/")
}

/// How a changed file reads in the plan: its status, followed by what Git
/// showed of the file as a whole, or only that when nothing else changed,
/// such as `mode 100755 -> 100644` or `symlink deleted`.
fn file_status(status: &str, list: &[&Change]) -> String {
    let whole: Vec<&str> = list
        .iter()
        .filter_map(|change| match change {
            Change::FileLevel(what) | Change::Origin(what) => Some(what.as_str()),
            _ => None,
        })
        .collect();
    let lines = list
        .iter()
        .any(|change| !matches!(change, Change::FileLevel(_) | Change::Origin(_)));
    match (whole.is_empty(), lines) {
        (true, _) => status.to_owned(),
        (false, true) => format!("{status}, {}", whole.join(", ")),
        (false, false) => whole.join(", "),
    }
}

/// Whether a line holds only a comment, which names things without using them.
fn comment_only(line: &str) -> bool {
    let line = line.trim_start();
    (line.starts_with("//") && !doc_line(line))
        || (line.starts_with('#') && !line.starts_with("#[") && !line.starts_with("#!["))
        || line.starts_with("--")
        || line.starts_with("/*")
        || line.starts_with("* ")
        || line == "*"
}

/// Whether a file is code in a language some runner tests: Rust, Python,
/// JavaScript, TypeScript and their components, Dart, Ruby, Go, Zig, C#, Java,
/// Kotlin, Scala, PHP, Elixir or Swift. Anything else changes tests only as data.
fn runner_language(file: &str) -> bool {
    file.ends_with(".rs")
        || file.ends_with(".py")
        || file.ends_with(".go")
        || file.ends_with(".rb")
        || file.ends_with(".dart")
        || file.ends_with(".zig")
        || file.ends_with(".scala")
        || is_js_file(file)
        || Family::of(file).is_some()
}

fn is_c_cpp_header(file: &str) -> bool {
    matches!(
        Path::new(file).extension().and_then(|e| e.to_str()),
        Some("h" | "hh" | "hpp" | "hxx" | "h++" | "ipp" | "tpp" | "inl")
    )
}

fn is_c_cpp_file(file: &str) -> bool {
    matches!(
        Path::new(file).extension().and_then(|e| e.to_str()),
        Some("c" | "cc" | "cpp" | "cxx" | "c++")
    ) || is_c_cpp_header(file)
}

fn is_cmake_config_file(name: &str) -> bool {
    matches!(
        name,
        "CMakeLists.txt"
            | "CMakePresets.json"
            | "CMakeUserPresets.json"
            | "CTestConfig.cmake"
            | "CTestCustom.cmake"
            | "CTestCustom.ctest"
    ) || name.ends_with(".cmake")
}

fn is_sbt_config_file(name: &str, file: &str) -> bool {
    matches!(name, "build.sbt" | ".sbtopts" | ".jvmopts")
        || name.ends_with(".sbt")
        || (has_dir_segment(file, "project")
            && (name == "build.properties" || name.ends_with(".sbt") || name.ends_with(".scala")))
}

fn is_nextjs_or_sveltekit_config(name: &str) -> bool {
    name.starts_with("next.config.") || name.starts_with("svelte.config.")
}

fn is_nextjs_or_sveltekit_hook_rel(rel: &str, index: &Index, runner_root: &str) -> bool {
    let Some(stem) = crate::runners::js_test_stem(rel) else {
        return false;
    };
    let dir = file_dir(rel);
    if !matches!(dir, "" | "src") {
        return false;
    }
    if matches!(stem, "middleware" | "hooks.server" | "hooks.client") {
        return true;
    }
    if stem == "hooks" {
        let has_sveltekit = index.files.keys().any(|f| {
            under(f, runner_root)
                && (file_name(f).starts_with("svelte.config.") || has_dir_segment(f, "src/routes"))
        });
        return has_sveltekit;
    }
    false
}

/// Whether a Rust line is documentation, whose examples run as doctests.
fn doc_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("///")
        || line.starts_with("//!")
        || line.starts_with("#[doc")
        || line.starts_with("#![doc")
}

/// Whether a line uses `word` the way code uses a definition of `kind`:
/// functions and methods by a call, anything else by name.
fn used_as(line: &str, word: &str, kind: &str) -> bool {
    if !matches!(kind, "function" | "method") {
        return has_word(line, word);
    }
    line.match_indices(word).any(|(at, _)| {
        let after = &line[at + word.len()..];
        let before = &line[..at];
        // `fn main(` defines a function of the same name; it does not call one.
        let defines = before
            .trim_end()
            .rsplit(|c: char| !is_ident(c))
            .next()
            .is_some_and(|keyword| matches!(keyword, "fn" | "def" | "func" | "function"));
        !before.chars().next_back().is_some_and(is_ident)
            && !defines
            && (after.trim_start().starts_with('(') || after.starts_with("::<"))
    })
}

/// The type behind a trait method its callers reach implicitly, such as
/// `Money` for `Money::fmt`, which `format!` and `to_string` call. For a method
/// the walk `reached`, `new` is left out: callers name it, so its links are in
/// the index, and its type's users are no closer to the change.
fn implicit_type(index: &Index, id: usize, reached: bool) -> Option<usize> {
    let definition = &index.definitions[id];
    if definition.kind != "method"
        || !UBIQUITOUS.contains(&short(definition))
        || (reached && matches!(short(definition), "new" | "constructor" | "__init__"))
    {
        return None;
    }
    let (parent, _) = definition.qualified.rsplit_once("::")?;
    index
        .definitions
        .iter()
        .position(|other| other.qualified == parent && other.kind != "method")
}

fn implicitly(definitions: &[Definition], method: usize, type_id: usize) -> String {
    format!(
        "{} is called implicitly; traced through type {}",
        short(&definitions[method]),
        name(&definitions[type_id])
    )
}

/// Quoted strings on a line, single or double.
fn literals(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for quote in ['"', '\''] {
        let mut parts = line.split(quote);
        parts.next();
        while let Some(inside) = parts.next() {
            if !inside.is_empty() {
                found.push(inside.to_owned());
            }
            parts.next();
        }
    }
    found
}

/// A path written relative to the file that names it, as a workspace path.
fn resolve(from: &str, literal: &str) -> Option<String> {
    resolve_relative_path(from, literal).filter(|path| !path.is_empty())
}

/// Files Rust documentation includes, such as a README behind
/// `#![doc = include_str!("../README.md")]`, with the including file and item.
type DocIncludes = BTreeMap<String, Vec<(String, Option<usize>)>>;

fn doc_includes(index: &Index, texts: &mut Texts) -> DocIncludes {
    let mut found = DocIncludes::new();
    for (path, line) in find(index, texts, "include_str!", false).unwrap_or_default() {
        if !path.ends_with(".rs") {
            continue;
        }
        let Some(text) = texts.line(&path, line) else {
            continue;
        };
        let trimmed = text.trim_start();
        if !(trimmed.starts_with("#![doc") || trimmed.starts_with("#[doc")) {
            continue;
        }
        let item = if trimmed.starts_with("#![") {
            None
        } else {
            documented_item(index, &path, line)
        };
        for literal in literals(text) {
            if let Some(included) = resolve(&path, &literal) {
                found
                    .entry(included)
                    .or_default()
                    .push((path.clone(), item));
            }
        }
    }
    found
}

/// The item whose `///` docs hold a line, or `None` for a file's own docs.
fn documented_item(index: &Index, file: &str, line: usize) -> Option<usize> {
    enclosing(index, file, line)
        .filter(|&id| !matches!(index.definitions[id].kind.as_str(), "file" | "module"))
}

/// Rust documentation examples a change reaches.
#[derive(Default)]
struct DocHits {
    /// The file and the item whose own docs hold the examples, or `None`
    /// for every example in the file, with why.
    examples: BTreeMap<(String, Option<usize>), String>,
    /// Files with documentation Justless cannot read: their crate's doctests
    /// run unfiltered, with why.
    crates: BTreeMap<String, String>,
}

impl DocHits {
    fn example(&mut self, file: &str, item: Option<usize>, why: &str) {
        self.examples
            .entry((file.to_owned(), item))
            .or_insert_with(|| why.to_owned());
    }

    fn crate_of(&mut self, file: &str, why: &str) {
        self.crates
            .entry(file.to_owned())
            .or_insert_with(|| why.to_owned());
    }
}

/// What one item's documentation runs: examples rustdoc finds in it, or the
/// whole crate's doctests when its text cannot be read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DocRun {
    Examples,
    Crate,
}

/// Whether documentation holds an example rustdoc runs, `ignore`d ones
/// included with `ignored`. Included files count; one that cannot be read
/// runs the crate's doctests.
fn doc_run(texts: &mut Texts, file: &str, group: &Group, ignored: bool) -> Option<DocRun> {
    if group.unknown {
        return Some(DocRun::Crate);
    }
    if group.runs(ignored) {
        return Some(DocRun::Examples);
    }
    for include in &group.includes {
        let Some(text) = resolve(file, include).and_then(|path| texts.get(&path)) else {
            return Some(DocRun::Crate);
        };
        if markdown_examples(text)
            .iter()
            .any(|example| ignored || !example.ignored)
        {
            return Some(DocRun::Examples);
        }
    }
    None
}

/// The item whose own outer docs `group` is, or `None` when rustdoc names
/// the examples otherwise, as for a file's docs or an enum variant's.
fn documented_by(index: &Index, file: &str, group: &Group) -> Option<usize> {
    if group.inner {
        return None;
    }
    let first = group.first();
    let id = documented_item(index, file, first)?;
    let definition = &index.definitions[id];
    (definition.location.start <= first && first < definition.declaration).then_some(id)
}

/// The test filter that selects an item's doctests. rustdoc names a method
/// after its type with any generics, as in `Shop<T>::total (line 4)`, so a
/// method matches on `::total (line ` instead of its indexed name.
fn doc_filter(definition: &Definition) -> String {
    if definition.kind == "method" {
        format!("::{} (line ", short(definition))
    } else {
        name(definition).to_owned()
    }
}

/// Records the Rust documentation examples on `path:line` when that line is
/// documentation, or lies in a file documentation includes. With `fenced`, the
/// line must sit in a code block rustdoc runs. Returns whether it was
/// documentation.
#[allow(clippy::too_many_arguments)]
fn doc_example(
    index: &Index,
    texts: &mut Texts,
    includes: &DocIncludes,
    path: &str,
    line: usize,
    fenced: bool,
    ignored: bool,
    why: &str,
    hits: &mut DocHits,
) -> bool {
    if let Some(includers) = includes.get(path) {
        let inside = texts.get(path).is_some_and(|text| {
            markdown_examples(text).iter().any(|example| {
                (ignored || !example.ignored) && example.start <= line && line <= example.end
            })
        });
        if !fenced || inside {
            for (file, item) in includers {
                hits.example(file, *item, why);
            }
        }
        return true;
    }
    if !path.ends_with(".rs") {
        return false;
    }
    let Some(text) = texts.line(path, line).map(str::to_owned) else {
        return false;
    };
    // Most lines that name a symbol are code; only parse for one that may be docs.
    if !doc_like(&text) && !texts.spans_lines(path) {
        return false;
    }
    let Some(docs) = texts.docs(path) else {
        return false;
    };
    if docs.opaque(line, &text) {
        hits.crate_of(path, why);
        return true;
    }
    let Some(group) = docs.at(line) else {
        return false;
    };
    if group.unknown {
        hits.crate_of(path, why);
    } else if !fenced || group.in_example(line, ignored) {
        hits.example(path, documented_by(index, path, group), why);
    }
    true
}

/// Records the examples that changed documentation in a Rust file runs: every
/// example in the file when a changed line is documentation holding one, and
/// the crate's when the documentation cannot be read.
fn changed_docs(
    texts: &mut Texts,
    file: &str,
    text: &[String],
    changed: &BTreeSet<usize>,
    ignored: bool,
    hits: &mut DocHits,
) {
    let doc_line_changed = changed.iter().any(|&line| {
        line.checked_sub(1)
            .and_then(|at| text.get(at))
            .is_some_and(|line| doc_like(line))
    });
    if !doc_line_changed && !texts.spans_lines(file) {
        return;
    }
    let Some(docs) = texts.docs(file) else {
        return;
    };
    let mut groups = BTreeSet::new();
    for &line in changed {
        let Some(text) = line.checked_sub(1).and_then(|at| text.get(at)) else {
            continue;
        };
        if docs.opaque(line, text) {
            hits.crate_of(
                file,
                &format!("changed documentation at {file}:{line} that Justless cannot read"),
            );
        } else if let Some(at) = docs.groups.iter().position(|g| g.covers(line))
            && groups.insert(at)
        {
            match doc_run(texts, file, &docs.groups[at], ignored) {
                Some(DocRun::Crate) => hits.crate_of(
                    file,
                    &format!("changed documentation at {file}:{line} that Justless cannot read"),
                ),
                Some(DocRun::Examples) => hits.example(
                    file,
                    None,
                    &format!("changed documentation with an example at {file}:{line}"),
                ),
                None => {}
            }
        }
    }
}

/// Which runners a dependency or configuration file belongs to.
fn concerns(kind: Kind, name: &str, file: &str) -> bool {
    match name {
        "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml" => kind.is_cargo(),
        "nextest.toml" => kind == Kind::Nextest,
        "uv.lock" | "poetry.lock" | "Pipfile.lock" | "pyproject.toml" | "setup.py"
        | "setup.cfg" | "pytest.ini" | "tox.ini" | "conftest.py" => kind == Kind::Pytest,
        "package-lock.json"
        | "pnpm-lock.yaml"
        | "yarn.lock"
        | "bun.lock"
        | "bun.lockb"
        | "package.json"
        | ".swcrc"
        | "pnpm-workspace.yaml"
        | "turbo.json"
        | "nx.json"
        | "lerna.json" => kind.is_js(),
        "bunfig.toml" => kind == Kind::Bun,
        "deno.json" | "deno.jsonc" | "deno.lock" | "import_map.json" | "import-map.json" => {
            kind == Kind::DenoTest
        }
        "go.sum" | "go.mod" | "go.work" => kind == Kind::Go,
        "build.zig" | "build.zig.zon" => kind == Kind::ZigTest,
        "Rakefile" => matches!(kind, Kind::Rspec | Kind::Minitest),
        "pom.xml" | "mvnw" | "mvnw.cmd" => kind == Kind::Maven,
        "build.gradle"
        | "build.gradle.kts"
        | "settings.gradle"
        | "settings.gradle.kts"
        | "gradle.properties"
        | "gradle.lockfile"
        | "gradlew"
        | "gradlew.bat" => kind == Kind::Gradle,
        "junit-platform.properties" => matches!(kind, Kind::Maven | Kind::Gradle | Kind::Sbt),
        "composer.json" | "composer.lock" | "phpunit.xml" | "phpunit.xml.dist"
        | "phpunit.dist.xml" => kind == Kind::Phpunit,
        "mix.exs" | "mix.lock" | "test_helper.exs" => kind == Kind::Mix,
        "Package.swift" | "Package.resolved" => kind == Kind::Swift,
        _ if is_cmake_config_file(name) => kind == Kind::Ctest,
        _ if is_sbt_config_file(name, file) => kind == Kind::Sbt,
        _ if dotnet_build_file(name)
            || dotnet_test_config(name)
            || name == "packages.lock.json" =>
        {
            kind == Kind::Dotnet
        }
        _ if has_dir_segment(file, ".mvn") => kind == Kind::Maven,
        _ if has_dir_segment(file, "gradle/wrapper")
            || has_dir_segment(file, "buildSrc")
            || name.ends_with(".gradle")
            || name.ends_with(".gradle.kts")
            || (name.ends_with(".versions.toml") && has_dir_segment(file, "gradle")) =>
        {
            kind == Kind::Gradle
        }
        _ if name.starts_with("Package@swift") => kind == Kind::Swift,
        _ if name.ends_with(".exs") && has_dir_segment(file, "config") => kind == Kind::Mix,
        _ if name.starts_with("requirements") && name.ends_with(".txt") => kind == Kind::Pytest,
        _ if has_dir_segment(file, ".cargo/config") => kind.is_cargo(),
        _ if is_shared_dart_helper(file) => kind == Kind::DartTest,
        // Elixir, PHP, and JS/Mocha keep helpers under `test/support` too, so
        // only Ruby files and Ruby manifests belong exclusively to RSpec/Minitest.
        _ if (is_shared_ruby_helper(file)
            && (file.ends_with(".rb")
                || matches!(name, ".rspec" | "Gemfile" | "Gemfile.lock")))
            || name == ".ruby-version"
            || name.ends_with(".gemspec") =>
        {
            matches!(kind, Kind::Rspec | Kind::Minitest)
        }
        _ if name.starts_with("jest.config.") || name.starts_with("jest.setup.") => {
            kind == Kind::Jest
        }
        _ if name.starts_with("vitest.config.")
            || name.starts_with("vitest.setup.")
            || name.starts_with("vite.config.") =>
        {
            kind == Kind::Vitest
        }
        _ if name.starts_with("playwright.config.") => kind == Kind::Playwright,
        _ if name.starts_with(".mocharc.") => kind == Kind::Mocha,
        _ if is_bazel_config_or_build(name) => kind == Kind::BazelTest,
        _ if ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
            && name.ends_with(".json"))
            || name.starts_with("babel.config.")
            || name.starts_with(".babelrc")
            || is_nextjs_or_sveltekit_config(name)
            || (is_js_file(file)
                && crate::runners::js_test_stem(file).is_some_and(|stem| {
                    matches!(stem, "middleware" | "hooks.server" | "hooks.client")
                }))
            || is_shared_js_config_or_setup(file) =>
        {
            kind.is_js()
        }
        _ => true,
    }
}

fn is_bazel_config_or_build(name: &str) -> bool {
    matches!(
        name,
        "WORKSPACE"
            | "WORKSPACE.bazel"
            | "WORKSPACE.bzlmod"
            | "MODULE.bazel"
            | "MODULE.bazel.lock"
            | "REPO.bazel"
            | ".bazelrc"
            | ".bazelversion"
            | ".bazelignore"
            | "BUILD"
            | "BUILD.bazel"
    ) || name.ends_with(".bzl")
        || name.starts_with(".bazelrc.")
        || name.ends_with(".bazelrc")
}

/// How a changed file can change what every test sees, before any symbol is looked at.
fn file_trigger(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    file: &str,
) -> Option<Reason> {
    let name = file_name(file);
    let directory = file_dir(file);
    if !concerns(runner.kind, name, file) {
        return None;
    }
    if LOCKFILES.contains(&name) || (name.starts_with("requirements") && name.ends_with(".txt")) {
        return Some(Reason::new(
            "lockfile",
            format!("{file} changed: dependency versions can affect every test"),
        ));
    }
    if is_schema_codegen_config(file) {
        return Some(Reason::new(
            "schema-codegen",
            format!(
                "{file} changed: schema codegen or migration configuration can affect every test"
            ),
        ));
    }
    if file == "db/schema.rb"
        || file.ends_with("/db/schema.rb")
        || file == "db/structure.sql"
        || file.ends_with("/db/structure.sql")
    {
        return Some(Reason::new(
            "workspace-config",
            format!("{file} changed: global database schema dump can affect every test"),
        ));
    }
    let at_root = directory == runner.root;
    let workspace_config = match name {
        "rust-toolchain"
        | "rust-toolchain.toml"
        | ".ruby-version"
        | "pubspec.yaml"
        | "build.yaml"
        | "analysis_options.yaml"
        | "l10n.yaml"
        | "deno.json"
        | "deno.jsonc"
        | "import_map.json"
        | "import-map.json"
        | "build.zig"
        | "build.zig.zon" => true,
        "pyproject.toml"
        | "setup.py"
        | "setup.cfg"
        | ".swcrc"
        | "go.mod"
        | "go.work"
        | "package.json"
        | "pnpm-workspace.yaml"
        | "turbo.json"
        | "nx.json"
        | "lerna.json"
        | "Gemfile"
        | "Rakefile" => at_root,
        _ => {
            has_dir_segment(file, ".cargo/config")
                || (runner.kind == Kind::BazelTest && is_bazel_config_or_build(name))
                || (runner.kind == Kind::Ctest && is_cmake_config_file(name))
                || (runner.kind.is_js()
                    && (is_nextjs_or_sveltekit_config(name)
                        || (runner.contains(file)
                            && is_nextjs_or_sveltekit_hook_rel(
                                runner.relative(file),
                                index,
                                &runner.root,
                            ))))
                || (name.starts_with("build.") && name.ends_with(".yaml"))
                || name.ends_with(".gemspec")
                || ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
                    && name.ends_with(".json"))
                || name.starts_with("babel.config.")
                || name.starts_with(".babelrc")
        }
    };
    if workspace_config {
        return Some(Reason::new(
            "workspace-config",
            format!("{file} changed: build configuration can affect every test"),
        ));
    }
    let test_config = matches!(name, "pytest.ini" | "tox.ini")
        || (name == "conftest.py" && at_root)
        || (runner.kind == Kind::Nextest && name == "nextest.toml")
        || (runner.kind.is_js() && is_shared_js_config_or_setup(file))
        || (runner.kind == Kind::Mocha && name.starts_with(".mocharc."))
        || (runner.kind == Kind::DartTest && is_shared_dart_helper(file))
        || (matches!(runner.kind, Kind::Rspec | Kind::Minitest) && is_shared_ruby_helper(file))
        || name == ".env"
        || name.starts_with(".env.");
    if test_config {
        return Some(Reason::new(
            "test-config",
            format!("{file} changed: runner configuration"),
        ));
    }
    if runner.kind == Kind::Mocha {
        if mocha_requires_file(runner, file) {
            return Some(Reason::new(
                "test-config",
                format!("{file} changed: loaded by Mocha --require/config"),
            ));
        }
        if is_mocha_helper_or_setup(&runner.root, file) {
            return Some(Reason::new(
                "test-config",
                format!("{file} changed: shared Mocha test helper, setup, or fixture"),
            ));
        }
    }
    if runner.kind == Kind::Minitest && runner.contains(file) {
        let rel = runner.relative(file);
        if rel.starts_with("config/") || rel == "db/schema.rb" || rel == "db/structure.sql" {
            return Some(Reason::new(
                "workspace-config",
                format!(
                    "{file} changed: Rails application or schema configuration can affect every test"
                ),
            ));
        }
        if rel == "test/test_helper.rb"
            || rel == "test/application_system_test_case.rb"
            || rel.starts_with("test/support/")
            || rel.starts_with("test/fixtures/")
            || rel.starts_with("test/factories/")
            || (rel.starts_with("test/") && !rel.ends_with("_test.rb"))
        {
            return Some(Reason::new(
                "test-config",
                format!("{file} changed: shared Minitest helper, fixture, or support file"),
            ));
        }
    }
    if runner.kind.is_js()
        && let Some(config) = config_reference(workspace, index, &runner.root, file)
    {
        return Some(Reason::new(
            "test-config",
            format!("{file} changed: referenced by runner configuration {config}"),
        ));
    }
    if name == "Cargo.toml" && runner.kind.is_cargo() {
        let root_manifest = runner
            .cargo
            .as_ref()
            .is_some_and(|cargo| cargo.root_manifest == file);
        let text = justless_core::text::read_regular_to_string(&workspace.root.join(file))
            .unwrap_or_default();
        let single = runner
            .cargo
            .as_ref()
            .is_some_and(|cargo| cargo.packages.len() == 1);
        if root_manifest && (text.contains("[workspace") || text.contains("[profile") || single) {
            return Some(Reason::new(
                "workspace-config",
                format!("{file} changed: build configuration can affect every test"),
            ));
        }
    }
    if runner.kind.is_polyglot() {
        return polyglot_trigger(workspace, index, runner, file);
    }
    None
}

/// MSBuild project, solution and directory-wide build files, and the SDK and
/// package settings every .NET project reads.
fn dotnet_build_file(name: &str) -> bool {
    [
        ".csproj", ".fsproj", ".vbproj", ".sln", ".slnx", ".props", ".targets",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "global.json" | "nuget.config"
        )
}

/// .NET test runner settings.
fn dotnet_test_config(name: &str) -> bool {
    name.ends_with(".runsettings")
        || name.ends_with(".testconfig.json")
        || matches!(
            name,
            "xunit.runner.json" | "dotnet.config" | "testconfig.json"
        )
}

/// Build and runner configuration of the C#, Java, Kotlin, PHP, Elixir and
/// Swift runners, and changed test code their subsets cannot trace: helpers
/// and base classes in the test tree that the suite does not run as tests.
fn polyglot_trigger(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    file: &str,
) -> Option<Reason> {
    let name = file_name(file);
    let relative = if runner.contains(file) {
        runner.relative(file)
    } else {
        file
    };
    let build = match runner.kind {
        Kind::Maven => {
            matches!(name, "pom.xml" | "mvnw" | "mvnw.cmd") || has_dir_segment(file, ".mvn")
        }
        Kind::Gradle => {
            matches!(name, "gradle.properties" | "gradlew" | "gradlew.bat")
                || name.ends_with(".gradle")
                || name.ends_with(".gradle.kts")
                || has_dir_segment(file, "gradle/wrapper")
                || has_dir_segment(file, "buildSrc")
                || (name.ends_with(".versions.toml") && has_dir_segment(file, "gradle"))
        }
        Kind::Sbt => is_sbt_config_file(name, file),
        Kind::Dotnet => dotnet_build_file(name),
        Kind::Phpunit => name == "composer.json",
        Kind::Mix => {
            name == "mix.exs" || (name.ends_with(".exs") && relative.starts_with("config/"))
        }
        Kind::Swift => name == "Package.swift" || name.starts_with("Package@swift"),
        _ => false,
    };
    if build {
        return Some(Reason::new(
            "workspace-config",
            format!("{file} changed: build configuration can affect every test"),
        ));
    }
    let config = match runner.kind {
        Kind::Maven | Kind::Gradle | Kind::Sbt => name == "junit-platform.properties",
        Kind::Dotnet => dotnet_test_config(name),
        Kind::Phpunit => matches!(
            name,
            "phpunit.xml" | "phpunit.xml.dist" | "phpunit.dist.xml"
        ),
        Kind::Mix => name == "test_helper.exs",
        _ => false,
    };
    if config {
        return Some(Reason::new(
            "test-config",
            format!("{file} changed: runner configuration"),
        ));
    }
    // Code in the test tree that the suite does not run as a test file, such
    // as a helper or a base class, can change any test.
    if index.files.contains_key(file)
        && in_scope_language(runner, file)
        && in_test_tree(runner, file)
    {
        if let Err(why) = test_classes(workspace, index, runner, file) {
            return Some(Reason::new("ambiguous-filter", why));
        }
        if !polyglot_collects(workspace, index, runner, file) {
            return Some(Reason::new(
                "test-config",
                format!("{file} changed: shared test code the suite runs no tests from"),
            ));
        }
        // Surefire, Gradle and `dotnet test` filters take a class by its
        // name, which a helper such as `TestSupport` can share.
        if runner.kind.selects_classes() && !holds_indexed_test(index, file) {
            return Some(Reason::new(
                "test-config",
                format!(
                    "{file} changed: test code named like a test class that holds no test Justless finds, such as a helper"
                ),
            ));
        }
        let text = justless_core::text::read_regular_to_string(&workspace.root.join(file))
            .unwrap_or_default();
        if let Some(base) = abstract_types(&text).into_iter().next() {
            return Some(Reason::new(
                "test-config",
                format!(
                    "{file} changed: base test class {base} can change the tests that extend it"
                ),
            ));
        }
    }
    None
}

/// Types a C#, Java, Kotlin or PHP text declares `abstract`, which test
/// frameworks do not run themselves.
fn abstract_types(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if !words.contains(&"abstract") {
            continue;
        }
        if let Some(at) = words.iter().position(|word| *word == "class")
            && let Some(next) = words.get(at + 1)
        {
            let name: String = next
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                names.push(name);
            }
        }
    }
    names
}

/// The selection pipeline's shared, runner-independent facts.
#[derive(Default)]
struct Analysis {
    seeds: Vec<Seed>,
    /// `definition_id -> index in seeds` for O(1) deduplication and lookup.
    seed_ids: HashMap<usize, usize>,
    /// Changed files and how they changed.
    files: Vec<(String, String)>,
    /// Plan notes for the seeds.
    seed_notes: Vec<Note>,
    /// Changed Rust files whose target must compile even with no symbol seed.
    compile_files: BTreeSet<String>,
    /// Files whose changes could not be pinned to any test or symbol.
    unlinked: BTreeMap<String, Reason>,
    /// Files changed as a whole, with no line range to trace, such as a mode
    /// change or a binary body. Every runner falls back for them.
    file_level: BTreeMap<String, Reason>,
    /// Files with no test impact, and why.
    ignored: Vec<Note>,
    /// Tests or test files selected directly by a mention, by runner-independent key.
    mentioned_tests: BTreeMap<usize, Hit>,
    mentioned_files: BTreeMap<String, Hit>,
    /// Changed ranges that overlap a `macro_rules!` item, as (file, line, macro).
    macros: Vec<(String, usize, String)>,
    /// Files deleted outright.
    deleted: BTreeSet<String>,
    /// Rust documentation examples a change reaches.
    docs: DocHits,
    /// Whether the base command runs `ignore`d tests, so `ignore`d examples count.
    run_ignored: bool,
    /// Changed code files that nothing names by path.
    unmentioned_code: BTreeSet<String>,
    /// Lazily constructed JS/TS barrel & dynamic-import graph (when JS/TS files changed).
    js_graph: Option<JsGraph>,
    /// Lazily constructed Dart/Flutter import/export/part graph (when `.dart` files changed).
    dart_graph: Option<DartGraph>,
    /// Lazily constructed Ruby require & dynamic-loader graph (when `.rb` files changed).
    ruby_graph: Option<RubyGraph>,
    /// The C#, Java, Kotlin, PHP, Elixir and Swift name graph (when such files changed).
    type_graph: Option<TypeGraph>,
    /// Changed C#, Java, Kotlin, PHP, Elixir and Swift files and the files
    /// that name them, directly or through others.
    type_reach: BTreeSet<String>,
    /// Scala/JVM package & type reference graph for `sbt test`.
    scala_graph: Option<ScalaTypeGraph>,
    /// Changed Scala/Java files and the files that reach them in `scala_graph`.
    scala_reach: BTreeSet<String>,
    /// Changed API/IDL/SQL schema files (not ignored by `test.ignore`).
    schema_files: BTreeSet<String>,
    /// Changed schema files with at least one hunk outside concrete indexed
    /// schema symbols (or unindexed/empty/opaque diffs).
    schema_unindexed_hunks: BTreeMap<String, String>,
    /// Schema symbols removed or renamed from each changed schema file.
    schema_removed_symbols: BTreeMap<String, Vec<String>>,
    /// Concrete indexed schema symbol IDs directly touched by changed hunks.
    schema_hunk_seeds: BTreeMap<String, BTreeSet<usize>>,
}

impl Analysis {
    /// Adds a starting definition once. Returns whether it was new.
    fn add_seed(&mut self, id: usize, origin: String, rules: bool) -> bool {
        if self.seed_ids.contains_key(&id) {
            return false;
        }
        let pos = self.seeds.len();
        self.seed_ids.insert(id, pos);
        let mut seed = Seed::new(id, origin);
        seed.rules = rules;
        self.seeds.push(seed);
        true
    }
}

/// Builds the plan for every runner from the current Git changes, against
/// `HEAD` or, with `base`, the merge base of that ref and `HEAD`.
pub fn plan(
    workspace: &Workspace,
    index: &Index,
    runners: Vec<Runner>,
    settings: &TestSettings,
    no_fallback: bool,
    base: Option<&str>,
) -> Result<Plan> {
    let inside = git_text(workspace, &["rev-parse", "--is-inside-work-tree"]);
    if inside.as_deref() != Some("true") {
        anyhow::ensure!(base.is_none(), "--base needs a Git repository");
        let runners = runners
            .into_iter()
            .map(|runner| full_plan(&runner, vec![Reason::new("no-git", "not a Git checkout")]))
            .collect();
        return Ok(Plan {
            version: 1,
            base: "no Git checkout".into(),
            note: None,
            changes: Vec::new(),
            seeds: Vec::new(),
            ignored: Vec::new(),
            runners,
        });
    }
    let since = Since::resolve(workspace, false, base)?;
    let head = git_text(workspace, &["rev-parse", "--short", "HEAD"]);
    let base = match &since {
        Since::Base { name, short, .. } => format!("{name} (merge-base {short})"),
        _ => head
            .as_ref()
            .map_or_else(|| "no commits yet".to_owned(), |rev| format!("HEAD {rev}")),
    };
    let changes = changes(workspace, index, &since)?;
    // A clean tree on a branch is no reason to test nothing silently.
    let note = (changes.is_empty() && head.is_some() && matches!(since, Since::Head)).then(|| {
        format!(
            "No changes against HEAD. {}",
            justless_graph::context::base_hint(workspace, "test")
        )
    });
    // `cargo test -- --ignored` runs examples marked `ignore` too.
    let run_ignored = runners.iter().any(|runner| {
        runner.kind == Kind::Cargo
            && runner
                .base
                .iter()
                .any(|word| word == "--ignored" || word == "--include-ignored")
    });
    let mut analysis = analyze(
        workspace,
        index,
        &changes,
        settings,
        run_ignored,
        since.rev(),
    )?;
    // Code in a language no runner here runs, such as SQL or shell, reaches
    // tests only through what names it or links to it; otherwise it is data.
    // A link to a test counts when Justless has a runner for the test's
    // language, run here or not. A C#, Java, Kotlin, PHP, Elixir or Swift
    // test counts only when its runner runs here, as nothing runs it without
    // the project file that runner needs. Tests no runner knows vouch for
    // nothing, so the code falls back.
    for file in std::mem::take(&mut analysis.unmentioned_code) {
        // Non-migration schema files are checked per-runner with dedicated
        // schema soundness guards (and clear schema fallback messages).
        // Unlinked migration SQL files still fall through so existing
        // `data-unlinked` diagnostics stay intact alongside migration guards.
        if analysis.schema_files.contains(&file) && !is_schema_migration_file(&file) {
            continue;
        }
        let runnable = runners
            .iter()
            .any(|runner| in_scope_language(runner, &file));
        let run = |test: &str| {
            (runner_language(test) && Family::of(test).is_none() && !test.ends_with(".scala"))
                || runners.iter().any(|runner| in_scope(runner, test))
        };
        let linked = analysis.seeds.iter().any(|seed| {
            index.definitions[seed.id].location.file == file
                && (seed
                    .tests
                    .keys()
                    .any(|&test| run(&index.definitions[test].location.file))
                    || seed.files.keys().any(|test| run(test)))
        });
        if runnable || linked {
            continue;
        }
        if inert(&file) {
            analysis.ignored.push(Note::new(
                file,
                "no test impact (documentation or repository metadata)",
            ));
        } else {
            analysis.unlinked.entry(file.clone()).or_insert_with(|| {
                Reason::new(
                    "data-unlinked",
                    format!(
                        "{file} is not mentioned by indexed source, and no runner here runs its language"
                    ),
                )
            });
        }
    }
    sort_dedup_notes(&mut analysis.ignored);
    // Schema files that do not sit inside any single subdirectory runner's
    // root (such as a top-level `spec/openapi.yaml` shared by `backend/` and
    // `web/`, even when another runner sits at workspace root `""`) apply to
    // every runner in the workspace.
    let shared_schemas: BTreeSet<String> = analysis
        .schema_files
        .iter()
        .filter(|file| {
            !runners
                .iter()
                .any(|runner| !runner.root.is_empty() && runner.contains(file))
        })
        .cloned()
        .collect();
    let changes_notes: Vec<Note> = analysis
        .files
        .iter()
        .map(|(file, status)| Note::new(file.clone(), status.clone()))
        .collect();
    let full_on = build_globs(&workspace.root, &settings.full_suite_on);
    let mut plans = Vec::new();
    for runner in &runners {
        let mut runner_plan = plan_runner(
            workspace,
            index,
            runner,
            &analysis,
            &shared_schemas,
            no_fallback,
        );
        if let Some(globs) = &full_on {
            for (file, _) in &analysis.files {
                if runner_plan.mode != Mode::Command
                    && runner_plan.mode != Mode::Full
                    && globs.matched_path_or_any_parents(file, false).is_ignore()
                {
                    let reason =
                        Reason::new("configured", format!("{file} matches test.full_suite_on"));
                    runner_plan = escalate(runner, runner_plan, vec![reason], no_fallback);
                }
            }
        }
        plans.push(runner_plan);
    }
    Ok(Plan {
        version: 1,
        base,
        note,
        changes: changes_notes,
        seeds: analysis.seed_notes,
        ignored: analysis.ignored,
        runners: plans,
    })
}

fn analyze(
    workspace: &Workspace,
    index: &Index,
    changes: &[(String, Change)],
    settings: &TestSettings,
    run_ignored: bool,
    rev: &str,
) -> Result<Analysis> {
    let definitions = &index.definitions;
    let mut texts = Texts::new(workspace);
    let (changed_ids, section) = justless_graph::impact::changed_in(workspace, index, changes);
    let mut analysis = Analysis {
        run_ignored,
        ..Analysis::default()
    };
    let doc_includes = doc_includes(index, &mut texts);
    let ignore_globs = build_globs(&workspace.root, &settings.ignore);
    // Where each seed came from, as `affected --changes` reports it.
    let mut origins = BTreeMap::<usize, String>::new();
    let mut unknown = Vec::<(String, usize, usize)>::new();
    let mut changed_by_qualified = HashMap::<&str, usize>::with_capacity(changed_ids.len());
    for &id in &changed_ids {
        changed_by_qualified
            .entry(definitions[id].qualified.as_str())
            .or_insert(id);
    }
    for value in &section.values {
        let file = value["file"].as_str().unwrap_or_default().to_owned();
        if let Some(changed) = value["changed"].as_str()
            && let Some(qualified) = value["qualified"].as_str()
            && let Some(&id) = changed_by_qualified.get(qualified)
        {
            let origin = if value["references_deleted"].is_string() {
                format!(
                    "references removed {} at {changed}",
                    value["references_deleted"].as_str().unwrap_or_default()
                )
            } else {
                format!("changed {changed}")
            };
            origins.entry(id).or_insert(origin);
        }
        match value["note"].as_str() {
            Some("no enclosing indexed symbol") => unknown.push((
                file,
                value["start"].as_u64().unwrap_or(0) as usize,
                value["end"].as_u64().unwrap_or(0) as usize,
            )),
            Some("impact unknown") => {
                let removed = &value["removed"];
                unknown.push((
                    file,
                    removed[0].as_u64().unwrap_or(0) as usize,
                    removed[1].as_u64().unwrap_or(0) as usize,
                ));
            }
            _ => {}
        }
    }
    for &id in &changed_ids {
        let origin = origins
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("changed {}", definitions[id].location));
        // Code that names a removed item: its tests run, and its target is
        // built, but a name match alone is no reason to fall back.
        let rules = !origin.starts_with("references removed");
        analysis.add_seed(id, origin, rules);
    }

    // File-level facts: status, removed definitions, unenclosed changes.
    let mut by_file = BTreeMap::<&str, Vec<&Change>>::new();
    for (file, change) in changes {
        by_file.entry(file.as_str()).or_default().push(change);
    }
    let head_has =
        |file: &str| git_text(workspace, &["cat-file", "-e", &format!("{rev}:./{file}")]).is_some();
    // Names a documentation example may use to exercise a change, each with
    // the Rust files whose crates' doctests run when the name is too common to
    // search: names removed or written outside any definition here, and below
    // everything the change reaches.
    let mut doc_words = BTreeMap::<String, BTreeSet<String>>::new();
    for (file, list) in &by_file {
        let exists = fs::symlink_metadata(workspace.root.join(file)).is_ok();
        let tracked = head_has(file);
        let status = if !exists {
            "deleted"
        } else if !tracked {
            "added"
        } else if list
            .iter()
            .any(|change| matches!(change, Change::Unindexed))
        {
            "modified, not indexed"
        } else {
            "modified"
        };
        analysis
            .files
            .push(((*file).to_owned(), file_status(status, list)));
        // A change no line range shows cannot be traced to what depends on
        // it, even when tests name the file: every runner falls back.
        let opaque: Vec<&str> = list
            .iter()
            .filter_map(|change| match change {
                Change::FileLevel(what) => Some(what.as_str()),
                _ => None,
            })
            .collect();
        let exempt = inert(file)
            || ignore_globs
                .as_ref()
                .is_some_and(|globs| globs.matched_path_or_any_parents(file, false).is_ignore());
        if !opaque.is_empty() && !exempt {
            analysis.file_level.insert(
                (*file).to_owned(),
                Reason::new(
                    "no-line-diff",
                    format!("{file} changed without a line diff ({})", opaque.join(", ")),
                ),
            );
        }
        if !exists {
            analysis.deleted.insert((*file).to_owned());
        }
        let ignored_by_settings = ignore_globs
            .as_ref()
            .is_some_and(|globs| globs.matched_path_or_any_parents(file, false).is_ignore());
        let is_schema = is_schema_file(index, file)
            || (tracked
                && matches!(
                    Path::new(file).extension().and_then(|e| e.to_str()),
                    Some("yaml" | "yml" | "json" | "YAML" | "YML" | "JSON")
                )
                && git_text_raw(workspace, &["show", &format!("{rev}:./{file}")])
                    .is_some_and(|old| IdlLanguage::detect(file, &old).is_some()));
        if is_schema && !ignored_by_settings {
            analysis.schema_files.insert((*file).to_owned());
            if exists {
                if let Some(error) = index.errors.get(*file) {
                    analysis.schema_unindexed_hunks.insert(
                        (*file).to_owned(),
                        format!(
                            "{file} has a parse error ({})",
                            justless_reports::summary::short(error, 120)
                        ),
                    );
                } else if !index.files.contains_key(*file) {
                    analysis
                        .schema_unindexed_hunks
                        .insert((*file).to_owned(), format!("{file} is not indexed"));
                } else {
                    for change in list {
                        match change {
                            Change::Ranges(ranges) => {
                                for &(start, end) in ranges {
                                    for line_no in start..=end {
                                        if texts
                                            .line(file, line_no)
                                            .is_some_and(|line| line.trim().is_empty())
                                        {
                                            continue;
                                        }
                                        let concrete: Vec<usize> =
                                            defs_at_line(index, file, line_no)
                                                .into_iter()
                                                .filter(|&id| {
                                                    !matches!(
                                                        definitions[id].kind.as_str(),
                                                        "file" | "module" | "import"
                                                    )
                                                })
                                                .collect();
                                        if concrete.is_empty() {
                                            analysis
                                                .schema_unindexed_hunks
                                                .entry((*file).to_owned())
                                                .or_insert_with(|| {
                                                    format!(
                                                        "{file}:{line_no} is outside indexed schema symbols"
                                                    )
                                                });
                                        } else {
                                            let picked: Vec<usize> = concrete
                                                .iter()
                                                .copied()
                                                .filter(|&id| {
                                                    let span = &definitions[id].location;
                                                    let declared = (start..=end)
                                                        .contains(&definitions[id].declaration);
                                                    let innermost =
                                                        !concrete.iter().any(|&other| {
                                                            let inner =
                                                                &definitions[other].location;
                                                            inner != span
                                                                && span.start <= inner.start
                                                                && inner.end <= span.end
                                                        });
                                                    declared || innermost
                                                })
                                                .collect();
                                            for id in picked {
                                                analysis
                                                    .schema_hunk_seeds
                                                    .entry((*file).to_owned())
                                                    .or_default()
                                                    .insert(id);
                                                analysis.add_seed(
                                                    id,
                                                    format!("changed {file}:{start}-{end}"),
                                                    true,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Change::Deleted(deletions) => {
                                for deletion in deletions {
                                    if !deletion.symbols.is_empty() {
                                        analysis
                                            .schema_unindexed_hunks
                                            .entry((*file).to_owned())
                                            .or_insert_with(|| {
                                                format!(
                                                    "{file}:{} removed schema symbol(s)",
                                                    deletion.after.max(1)
                                                )
                                            });
                                        continue;
                                    }
                                    let anchor = deletion.after;
                                    let enclosing_sym = (anchor >= 1).then(|| {
                                        defs_at_line(index, file, anchor).into_iter().find(|&id| {
                                            let def = &definitions[id];
                                            !matches!(
                                                def.kind.as_str(),
                                                "file" | "module" | "import"
                                            ) && def.location.start <= anchor
                                                && anchor < def.location.end
                                        })
                                    });
                                    if let Some(Some(id)) = enclosing_sym {
                                        analysis
                                            .schema_hunk_seeds
                                            .entry((*file).to_owned())
                                            .or_default()
                                            .insert(id);
                                        analysis.add_seed(
                                            id,
                                            format!("changed {file}:{anchor}"),
                                            true,
                                        );
                                    } else {
                                        analysis
                                            .schema_unindexed_hunks
                                            .entry((*file).to_owned())
                                            .or_insert_with(|| {
                                                format!(
                                                    "{file}:{} deleted lines outside indexed schema symbols",
                                                    anchor.max(1)
                                                )
                                            });
                                    }
                                }
                            }
                            Change::Unindexed
                            | Change::Empty
                            | Change::StagedDiffers
                            | Change::FileLevel(_) => {
                                analysis
                                    .schema_unindexed_hunks
                                    .entry((*file).to_owned())
                                    .or_insert_with(|| {
                                        format!("{file} changed without indexed line ranges")
                                    });
                            }
                            Change::Origin(_) => {}
                        }
                    }
                }
            }
        }
        if language(index, file).is_none() && !is_schema {
            continue;
        }
        // Definitions present at the base and gone now, renamed ones included.
        if tracked {
            let before = git_text_raw(workspace, &["show", &format!("{rev}:./{file}")])
                .and_then(|text| symbols(file, text));
            let now = if exists {
                texts
                    .get(file)
                    .map(str::to_owned)
                    .and_then(|text| symbols(file, text))
            } else {
                Some(BTreeSet::new())
            };
            if let (Some(before), Some(now)) = (before, now) {
                let current: BTreeSet<&str> = now.iter().map(|(name, _)| name.as_str()).collect();
                let removed: BTreeSet<&str> = before
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .filter(|name| !current.contains(name))
                    .collect();
                if is_schema && !removed.is_empty() {
                    analysis.schema_removed_symbols.insert(
                        (*file).to_owned(),
                        removed.iter().map(|name| (*name).to_owned()).collect(),
                    );
                }
                for removed_name in removed {
                    analysis.seed_notes.push(Note::new(
                        removed_name.to_owned(),
                        format!("removed from {file}"),
                    ));
                    if file.ends_with(".rs") {
                        doc_words
                            .entry(removed_name.to_owned())
                            .or_default()
                            .insert((*file).to_owned());
                    }
                    if removed_name.len() < 3 || UBIQUITOUS.contains(&removed_name) {
                        continue;
                    }
                    match find(index, &mut texts, removed_name, true) {
                        Some(lines) => {
                            for (path, line) in lines {
                                if let Some(id) = enclosing(index, &path, line) {
                                    analysis.add_seed(
                                        id,
                                        format!(
                                            "references removed {removed_name} at {path}:{line}"
                                        ),
                                        false,
                                    );
                                }
                            }
                        }
                        None => {
                            analysis.unlinked.insert(
                                (*file).to_owned(),
                                Reason::new(
                                    "walk-capped",
                                    format!(
                                        "{removed_name}, removed from {file}, is named too often to follow"
                                    ),
                                ),
                            );
                        }
                    }
                }
            }
        }
        // Changes outside any definition: what the changed lines name.
        let lines: Vec<String> = texts
            .get(file)
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        let mut words = BTreeSet::new();
        for (unknown_file, start, end) in &unknown {
            if unknown_file != file {
                continue;
            }
            analysis.compile_files.insert((*file).to_owned());
            let changed: Vec<&str> = lines
                .iter()
                .skip(start.saturating_sub(1))
                .take(end.saturating_sub(*start) + 1)
                .map(String::as_str)
                .collect();
            words.extend(tokens(&changed));
        }
        for change in list {
            if let Change::Deleted(deletions) = change {
                for deletion in deletions {
                    let removed: Vec<&str> = deletion.lines.iter().map(String::as_str).collect();
                    // An import removes no definition, only the names it bound.
                    if deletion.symbols.iter().all(|(_, kind)| kind == "import") {
                        words.extend(tokens(&removed));
                    }
                }
                analysis.compile_files.insert((*file).to_owned());
            }
        }
        if file.ends_with(".rs") {
            for word in &words {
                doc_words
                    .entry(word.clone())
                    .or_default()
                    .insert((*file).to_owned());
            }
        }
        for word in words {
            for (offset, line) in lines.iter().enumerate() {
                if has_word(line, &word)
                    && let Some(id) = enclosing(index, file, offset + 1)
                {
                    analysis.add_seed(
                        id,
                        format!(
                            "uses {word}, which a change outside any definition of {file} names"
                        ),
                        true,
                    );
                }
            }
        }
        // Rust macros: a change inside `macro_rules!` reaches every expansion.
        if file.ends_with(".rs") {
            let ranges: Vec<(usize, usize)> = list
                .iter()
                .flat_map(|change| match change {
                    Change::Ranges(ranges) => ranges.clone(),
                    Change::Deleted(deletions) => deletions
                        .iter()
                        .map(|deletion| (deletion.after.max(1), deletion.after.max(1)))
                        .collect(),
                    _ => Vec::new(),
                })
                .collect();
            for (macro_name, start, end) in macro_spans(&lines) {
                if ranges.iter().any(|&(a, b)| a <= end && start <= b) {
                    analysis
                        .macros
                        .push(((*file).to_owned(), start, macro_name));
                }
            }
            // Changed documentation runs the examples in it, wherever the item
            // it documents leads. Lines removed count by their neighbors.
            let mut changed = BTreeSet::new();
            for change in list {
                match change {
                    Change::Ranges(ranges) => {
                        for &(start, end) in ranges {
                            changed.extend(start..=end);
                        }
                    }
                    Change::Deleted(deletions) => {
                        for deletion in deletions {
                            changed.insert(deletion.after.max(1));
                            changed.insert(deletion.after + 1);
                        }
                    }
                    _ => {}
                }
            }
            changed_docs(
                &mut texts,
                file,
                &lines,
                &changed,
                run_ignored,
                &mut analysis.docs,
            );
        }
    }
    analysis.files.sort();

    // Path mentions: a changed file named in indexed text selects what names it.
    let changed_files: Vec<String> = analysis.files.iter().map(|(f, _)| f.clone()).collect();
    for file in &changed_files {
        let mut candidates = vec![file.clone()];
        let parts: Vec<&str> = file.split('/').collect();
        for skip in 1..parts.len().saturating_sub(1) {
            candidates.push(parts[skip..].join("/"));
        }
        let base_name = parts.last().copied().unwrap_or_default();
        if base_name.contains('.') && base_name.len() >= 8 && !GENERIC_NAMES.contains(&base_name) {
            candidates.push(base_name.to_owned());
        }
        for depth in 2..parts.len() {
            candidates.push(parts[..depth].join("/"));
        }
        candidates.sort();
        candidates.dedup();
        let mut mentions = Vec::<(String, String, usize)>::new();
        for candidate in &candidates {
            let Some(lines) = find(index, &mut texts, candidate, false) else {
                // Named too often to follow. Code is traced through its symbols;
                // data with this many mentions cannot be pinned to a few tests.
                if language(index, file).is_none() {
                    analysis.unlinked.entry(file.clone()).or_insert_with(|| {
                        Reason::new(
                            "data-unlinked",
                            format!("{file} is named too often in indexed source to pin to tests"),
                        )
                    });
                }
                continue;
            };
            mentions.extend(
                lines
                    .into_iter()
                    .map(|(path, line)| (candidate.clone(), path, line)),
            );
        }
        // Paths relative to the file that names them, such as
        // `include_str!("../README.md")`, whatever the base name.
        if base_name.len() >= 3 {
            for (path, line) in find(index, &mut texts, base_name, false).unwrap_or_default() {
                let Some(text) = texts.line(&path, line) else {
                    continue;
                };
                for literal in literals(text) {
                    if literal.ends_with(base_name)
                        && resolve(&path, &literal).as_deref() == Some(file.as_str())
                    {
                        mentions.push((literal, path.clone(), line));
                    }
                }
            }
        }
        let mut mentioned = false;
        for (candidate, path, line) in mentions {
            if &path == file || under(&path, file) {
                continue;
            }
            // Schema-to-schema `$ref`/`import` links are already resolved in the
            // code graph; do not convert them into text-only path mentions.
            if is_schema_file(index, file) && is_schema_file(index, &path) {
                continue;
            }
            // Ancestor directories count only from code, not from prose.
            if language(index, &path).is_none() {
                continue;
            }
            let hit = || Hit {
                hops: 0,
                possible: true,
                why: format!("mentions {candidate} at {path}:{line}"),
            };
            // Documentation that includes the file: its examples run.
            if doc_example(
                index,
                &mut texts,
                &doc_includes,
                &path,
                line,
                false,
                run_ignored,
                &format!("its documentation includes {file} at {path}:{line}"),
                &mut analysis.docs,
            ) {
                mentioned = true;
                continue;
            }
            if let Some(test) = enclosing_test(index, &path, line) {
                analysis.mentioned_tests.entry(test).or_insert_with(hit);
                mentioned = true;
                continue;
            }
            let around = enclosing(index, &path, line);
            if let Some(id) = around
                && !matches!(definitions[id].kind.as_str(), "file" | "module")
            {
                // A mention is data flow, not a code change: no per-symbol rules.
                analysis.add_seed(
                    id,
                    format!("mentions changed {file} as {candidate} at {path}:{line}"),
                    false,
                );
                mentioned = true;
            } else if is_any_test_file(&path) {
                analysis
                    .mentioned_files
                    .entry(path.clone())
                    .or_insert_with(hit);
                mentioned = true;
            } else if runner_language(file) {
                // Code is traced through its own symbols; a path such as
                // `#[path = "..."]` or `include!` adds nothing to follow.
                mentioned = true;
            } else if !texts.line(&path, line).is_none_or(comment_only) {
                // Code at the top level of a non-test file uses the data. Its
                // importers depend on it; Rust has no such link, so its target
                // builds and the plan cannot vouch for a subset.
                mentioned = true;
                match around {
                    Some(module) if !path.ends_with(".rs") => {
                        analysis.add_seed(
                            module,
                            format!("mentions changed {file} as {candidate} at {path}:{line}"),
                            false,
                        );
                    }
                    _ => {
                        if path.ends_with(".rs") {
                            analysis.compile_files.insert(path.clone());
                        }
                        analysis.unlinked.entry(file.clone()).or_insert_with(|| {
                            Reason::new(
                                "data-unlinked",
                                format!(
                                    "{file} is used at the top level of {path}:{line}, which no test definition links to"
                                ),
                            )
                        });
                    }
                }
            }
        }
        if mentioned {
            continue;
        }
        let code = language(index, file).is_some();
        let ignored = ignore_globs
            .as_ref()
            .is_some_and(|globs| globs.matched_path_or_any_parents(file, false).is_ignore());
        if ignored {
            analysis
                .ignored
                .push(Note::new(file.clone(), "no test impact (test.ignore)"));
        } else if !code && inert(file) {
            analysis.ignored.push(Note::new(
                file.clone(),
                "no test impact (documentation or repository metadata)",
            ));
        } else if !code {
            // Data nothing names, such as a binary fixture: it cannot be traced.
            analysis.unlinked.entry(file.clone()).or_insert_with(|| {
                Reason::new(
                    "data-unlinked",
                    format!("{file} is not mentioned by indexed source"),
                )
            });
        } else {
            // Code nothing names: data too, unless a runner runs its language.
            analysis.unmentioned_code.insert(file.clone());
        }
    }

    // Reach from each seed on its own, so every changed symbol is accounted for.
    // Pass 1 walks non-(Rust module) seeds so Pass 2 can reuse their computed
    // reachability when expanding `#[cfg(test)]` and file-backed Rust modules.
    let mut name_cache = BTreeMap::<String, Option<Vec<(String, usize)>>>::new();
    let mut committed = BTreeMap::<String, Option<String>>::new();
    let mut rust_mod_positions = Vec::new();
    for position in 0..analysis.seeds.len() {
        let id = analysis.seeds[position].id;
        if is_rust_module(&definitions[id]) {
            rust_mod_positions.push(position);
            continue;
        }
        let seed = walk_seed(
            index,
            &mut texts,
            &doc_includes,
            &mut name_cache,
            &mut analysis.docs,
            run_ignored,
            id,
            true,
        );
        let target = &mut analysis.seeds[position];
        target.tests = seed.tests;
        target.files = seed.files;
        target.dependents = seed.dependents;
        target.exact_dependents = seed.exact_dependents;
        target.capped = seed.capped;
    }

    if !rust_mod_positions.is_empty() {
        let mut rust_mods = RustModuleIndex::build(index);
        let mut mod_updates = Vec::with_capacity(rust_mod_positions.len());
        for position in rust_mod_positions {
            let id = analysis.seeds[position].id;
            let mut seed = walk_seed(
                index,
                &mut texts,
                &doc_includes,
                &mut name_cache,
                &mut analysis.docs,
                run_ignored,
                id,
                true,
            );
            expand_rust_module_seed(
                workspace,
                index,
                &mut texts,
                &doc_includes,
                &mut name_cache,
                &mut committed,
                &mut analysis.docs,
                run_ignored,
                rev,
                &analysis.seeds,
                &analysis.seed_ids,
                &mut rust_mods,
                id,
                &mut seed,
            );
            mod_updates.push((position, seed));
        }
        for (position, seed) in mod_updates {
            let target = &mut analysis.seeds[position];
            target.tests = seed.tests;
            target.files = seed.files;
            target.dependents = seed.dependents;
            target.exact_dependents = seed.exact_dependents;
            target.capped = seed.capped;
            target.cfg_test_container = seed.cfg_test_container;
            target.module_checks = seed.module_checks;
            target.module_fallback = seed.module_fallback;
        }
    }

    let changed_matching = |files: &[(String, String)], pred: fn(&str) -> bool| -> Vec<String> {
        files
            .iter()
            .filter(|(f, _)| pred(f))
            .map(|(f, _)| f.clone())
            .collect()
    };

    // JS/TS barrel re-exports & static dynamic imports / require() / vi.mock()
    // augmentation: propagate from changed & reached JS/TS files to whole test files.
    let changed_js = changed_matching(&analysis.files, is_js_file);
    let reached_js = !analysis.schema_files.is_empty()
        && analysis.seeds.iter().any(|seed| {
            seed.dependents
                .keys()
                .any(|&dep| is_js_file(&definitions[dep].location.file))
        });
    if !changed_js.is_empty() || reached_js {
        let js_graph = JsGraph::build(workspace, index);
        for seed in &mut analysis.seeds {
            let js_starts = seed_matching_files(definitions, seed, is_js_file);
            if !js_starts.is_empty() {
                record_direct_hits(
                    &mut seed.files,
                    js_graph
                        .reach_from(index, &js_starts)
                        .test_files
                        .into_iter()
                        .map(|(f, (_, why, _))| (f, why)),
                );
            }
        }
        // Also propagate directly from changed JS/TS files that had no symbol seed
        // (such as barrel files holding only `export * from '...'` statements).
        if !changed_js.is_empty() {
            record_direct_hits(
                &mut analysis.mentioned_files,
                js_graph
                    .reach_from(index, &changed_js)
                    .test_files
                    .into_iter()
                    .map(|(f, (_, why, _))| (f, why)),
            );
        }
        analysis.js_graph = Some(js_graph);
    }

    // Dart / Flutter `import`, `export`, and `part` augmentation.
    let changed_dart = changed_matching(&analysis.files, |f| f.ends_with(".dart"));
    if !changed_dart.is_empty() {
        let dart_graph = DartGraph::build(workspace, index);
        for seed in &mut analysis.seeds {
            let seed_def = &definitions[seed.id];
            if !seed_def.location.file.ends_with(".dart") || seed_def.test {
                continue;
            }
            let dart_starts = seed_matching_files(definitions, seed, |f| f.ends_with(".dart"));
            record_module_hits(&mut seed.files, dart_graph.reach_from(&dart_starts));
        }
        record_module_hits(
            &mut analysis.mentioned_files,
            dart_graph.reach_from(&changed_dart),
        );
        analysis.dart_graph = Some(dart_graph);
    }

    // Ruby RSpec subject matching & static `require_relative`/`require` augmentation.
    if analysis.files.iter().any(|(file, _)| file.ends_with(".rb")) {
        let ruby_graph = RubyGraph::build(workspace, index);
        for seed in &mut analysis.seeds {
            let seed_def = &definitions[seed.id];
            if !seed_def.location.file.ends_with(".rb") || seed_def.test {
                continue;
            }
            let rb_starts = seed_matching_files(definitions, seed, |f| f.ends_with(".rb"));
            let rb_ids: Vec<usize> = std::iter::once(seed.id)
                .chain(
                    seed.dependents
                        .keys()
                        .copied()
                        .filter(|&dep| definitions[dep].location.file.ends_with(".rb")),
                )
                .collect();
            record_module_hits(&mut seed.files, ruby_graph.reach_from(&rb_starts));
            for (test_id, hops, inferred) in rspec_subject_tests(index, &rb_ids) {
                seed.tests.entry(test_id).or_insert(Hit {
                    hops,
                    possible: inferred,
                    why: format!("RSpec.describe subject matches {}", name(seed_def)),
                });
            }
        }
        analysis.ruby_graph = Some(ruby_graph);
    }

    // C#, Java, Kotlin, PHP, Elixir and Swift: test files that name what a
    // changed file declares, or name a file that does, through a package,
    // namespace, module or import. Calls between these languages are only
    // inferred, so these name links are what vouch for a subset.
    if analysis
        .files
        .iter()
        .any(|(file, _)| Family::of(file).is_some())
    {
        let graph = TypeGraph::build(workspace, index);
        for seed in &mut analysis.seeds {
            let file = &definitions[seed.id].location.file;
            if Family::of(file).is_none() {
                continue;
            }
            if is_polyglot_test_file(file) {
                seed.files
                    .entry(file.clone())
                    .or_insert_with(|| Hit::direct("changed test".into()));
            }
            record_module_hits(
                &mut seed.files,
                graph.reach_from(std::slice::from_ref(file)),
            );
        }
        let changed: Vec<String> = analysis
            .files
            .iter()
            .filter(|(file, _)| Family::of(file).is_some() && !analysis.deleted.contains(file))
            .map(|(file, _)| file.clone())
            .collect();
        let reach = graph.reach_from(&changed);
        analysis.type_reach.extend(changed.iter().cloned());
        analysis
            .type_reach
            .extend(reach.reached_files.iter().cloned());
        for file in &changed {
            if is_polyglot_test_file(file) {
                analysis
                    .mentioned_files
                    .entry(file.clone())
                    .or_insert_with(|| Hit::direct("changed test".into()));
            }
        }
        record_module_hits(&mut analysis.mentioned_files, reach);
        analysis.type_graph = Some(graph);
    }

    // Scala (`sbt test`): package, wildcard import, package-object / implicit /
    // given, and Java-interop name reachability across `.scala` and `.java` files.
    let has_scala_in_index = index.files.keys().any(|f| f.ends_with(".scala"));
    if has_scala_in_index
        && analysis
            .files
            .iter()
            .any(|(file, _)| file.ends_with(".scala") || file.ends_with(".java"))
    {
        let graph = ScalaTypeGraph::build(workspace, index);
        for seed in &mut analysis.seeds {
            let file = &definitions[seed.id].location.file;
            if !(file.ends_with(".scala") || file.ends_with(".java")) {
                continue;
            }
            if is_sbt_test_file(file) {
                seed.files
                    .entry(file.clone())
                    .or_insert_with(|| Hit::direct("changed test".into()));
            }
            record_direct_hits(
                &mut seed.files,
                graph.reach_from(std::slice::from_ref(file)).1.into_iter(),
            );
        }
        let changed: Vec<String> = analysis
            .files
            .iter()
            .filter(|(file, _)| {
                (file.ends_with(".scala") || file.ends_with(".java"))
                    && !analysis.deleted.contains(file)
            })
            .map(|(file, _)| file.clone())
            .collect();
        let (reached_all, reached_tests) = graph.reach_from(&changed);
        analysis.scala_reach.extend(changed.iter().cloned());
        analysis.scala_reach.extend(reached_all);
        for file in &changed {
            if is_sbt_test_file(file) {
                analysis
                    .mentioned_files
                    .entry(file.clone())
                    .or_insert_with(|| Hit::direct("changed test".into()));
            }
        }
        record_direct_hits(&mut analysis.mentioned_files, reached_tests);
        analysis.scala_graph = Some(graph);
    }

    // An example exercises a change only through a name on the way to it, such
    // as the public function it calls, so the examples that name anything the
    // change reaches run too. A method too common to search by name, such as
    // `new`, is found by its type, and a name too common to search at all runs
    // its crate's doctests.
    for seed in &analysis.seeds {
        for id in std::iter::once(seed.id).chain(seed.dependents.keys().copied()) {
            let definition = &definitions[id];
            let file = &definition.location.file;
            if definition.test
                || !file.ends_with(".rs")
                || matches!(definition.kind.as_str(), "file" | "module" | "import")
            {
                continue;
            }
            let mut word = short(definition);
            if (word.len() < 3 || UBIQUITOUS.contains(&word))
                && definition.kind == "method"
                && let Some((parent, _)) = definition.qualified.rsplit_once("::")
            {
                word = parent.rsplit("::").next().unwrap_or(parent);
            }
            doc_words
                .entry(word.to_owned())
                .or_default()
                .insert(file.clone());
        }
    }
    let mut searched: BTreeSet<String> = doc_words.keys().cloned().collect();
    while let Some((word, files)) = doc_words.pop_first() {
        let lines = name_cache
            .entry(word.clone())
            .or_insert_with(|| find(index, &mut texts, &word, true))
            .clone();
        let Some(lines) = lines else {
            for file in &files {
                analysis.docs.crate_of(
                    file,
                    &format!("{word} is named too often to find the examples that use it"),
                );
            }
            continue;
        };
        for (path, line) in lines {
            if !path.ends_with(".rs") {
                // An included file, such as a README.
            } else if let Some(text) = texts.line(&path, line) {
                // Examples call a re-export by its own name, as `cost` for
                // `pub use inner::price as cost;`.
                for alias in aliases(text, &word) {
                    if searched.insert(alias.clone()) {
                        doc_words.insert(alias, files.clone());
                    }
                }
                // Parsing a file for its examples costs more than the search.
                if !texts.may_hold_examples(&path) {
                    continue;
                }
            }
            doc_example(
                index,
                &mut texts,
                &doc_includes,
                &path,
                line,
                true,
                run_ignored,
                &format!("its example names {word} at {path}:{line}"),
                &mut analysis.docs,
            );
        }
    }

    // A seed that did not exist at the base and nothing reaches cannot change a test.
    for seed in &mut analysis.seeds {
        let definition = &definitions[seed.id];
        if matches!(definition.kind.as_str(), "file" | "module") {
            continue;
        }
        let file = &definition.location.file;
        let word = short(definition);
        let before = committed
            .entry(file.clone())
            .or_insert_with(|| git_text_raw(workspace, &["show", &format!("{rev}:./{file}")]));
        seed.new = before
            .as_deref()
            .is_none_or(|text| !text.lines().any(|line| has_word(line, word)));
        // A new method that overrides or shadows another is already called by
        // name, though no link reaches it: it counts as used.
        if seed.new {
            let span = &definition.location;
            let named = name_cache
                .entry(word.to_owned())
                .or_insert_with(|| find(index, &mut texts, word, true))
                .clone();
            seed.unused = named.is_some_and(|lines| {
                lines
                    .iter()
                    .all(|(path, line)| path == file && span.start <= *line && *line <= span.end)
            });
        }
    }
    for seed in &analysis.seeds {
        let definition = &definitions[seed.id];
        analysis.seed_notes.push(Note::new(
            justless_graph::map::label(definition),
            if seed.new {
                format!("{} (new)", seed.origin)
            } else {
                seed.origin.clone()
            },
        ));
    }
    sort_dedup_notes(&mut analysis.seed_notes);
    Ok(analysis)
}

fn git_text_raw(workspace: &Workspace, args: &[&str]) -> Option<String> {
    let output = workspace.git(args).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn is_rust_module(def: &Definition) -> bool {
    def.kind == "module" && def.location.file.ends_with(".rs")
}

#[allow(clippy::too_many_arguments)]
fn walk_seed(
    index: &Index,
    texts: &mut Texts,
    doc_includes: &DocIncludes,
    name_cache: &mut BTreeMap<String, Option<Vec<(String, usize)>>>,
    docs: &mut DocHits,
    run_ignored: bool,
    id: usize,
    use_name_net: bool,
) -> Seed {
    let definitions = &index.definitions;
    let mut seed = Seed::new(id, String::new());
    if definitions[id].test {
        seed.tests.insert(
            id,
            Hit {
                hops: 0,
                possible: false,
                why: "changed test".into(),
            },
        );
    }
    // A Vue, Svelte or Astro component is imported whole, so a change to a
    // function in its script reaches whatever imports the component too,
    // and so does a change that a function in a component depends on.
    let mut starts = vec![id];
    starts.extend(component(index, &definitions[id].location.file).filter(|&file| file != id));
    let mut started_nodes: HashSet<usize> = starts.iter().copied().collect();
    let reached = walk(index, &starts, DEPTH);
    if walk_capped(&reached) {
        seed.capped = Some(name(&definitions[id]).to_owned());
    }
    collect(index, &reached, &BTreeMap::new(), false, &mut seed);
    // Schema seeds also merge `Index::related_tests` (which uses
    // `related_tests_from_seeds_where` to expand schema-linked code types and
    // their owned methods cleanly across language boundaries).
    if is_schema_file(index, &definitions[id].location.file)
        && !matches!(definitions[id].kind.as_str(), "file" | "module" | "import")
    {
        let related = index.related_tests(id, MAX_NAMES + 1);
        if related.len() > MAX_NAMES {
            seed.capped = Some(name(&definitions[id]).to_owned());
        } else {
            let sym = name(&definitions[id]);
            for (test_id, hops, inferred) in related {
                let suffix = if hops == 1 { "" } else { "s" };
                insert_better_hit(
                    &mut seed.tests,
                    test_id,
                    Hit {
                        hops,
                        possible: inferred,
                        why: format!("graph-linked from schema {sym} ({hops} hop{suffix})"),
                    },
                );
            }
        }
    }
    let mut inside = components_reached(index, &reached);
    for _ in 0..8 {
        inside.retain(|node, _| !started_nodes.contains(node));
        if inside.is_empty() {
            break;
        }
        started_nodes.extend(inside.keys().copied());
        let mut next = BTreeMap::new();
        for possible in [false, true] {
            let notes: BTreeMap<usize, String> = inside
                .iter()
                .filter(|(_, (inferred, _))| *inferred == possible)
                .map(|(&node, (_, note))| (node, note.clone()))
                .collect();
            if notes.is_empty() {
                continue;
            }
            let from: Vec<usize> = notes.keys().copied().collect();
            let reached = walk(index, &from, DEPTH);
            if walk_capped(&reached) {
                seed.capped = Some(name(&definitions[from[0]]).to_owned());
            }
            collect(index, &reached, &notes, possible, &mut seed);
            for (node, (inferred, note)) in components_reached(index, &reached) {
                next.entry(node).or_insert((inferred || possible, note));
            }
        }
        inside = next;
    }
    inside.retain(|node, _| !started_nodes.contains(node));
    if !inside.is_empty() {
        seed.capped = Some(name(&definitions[id]).to_owned());
    }
    // Walks that start past the symbol: the types of trait methods called
    // implicitly, and code that names the symbol where the index has no link.
    let mut further = BTreeMap::<usize, String>::new();
    if let Some(type_id) = implicit_type(index, id, false) {
        further.insert(type_id, implicitly(definitions, id, type_id));
    }
    // The name net: tests whose body names the symbol, such as inside a
    // macro the index does not expand, and other code that does the same.
    let definition = &definitions[id];
    let word = short(definition);
    let family = language_family(index, &definition.location.file);
    if use_name_net
        && word.len() >= 3
        && !UBIQUITOUS.contains(&word)
        && !definition.test
        && !matches!(definition.kind.as_str(), "file" | "module")
    {
        let lines = name_cache
            .entry(word.to_owned())
            .or_insert_with(|| find(index, texts, word, true))
            .clone();
        match lines {
            Some(lines) => {
                for (path, line) in lines {
                    // Documentation examples that name the symbol, wherever they sit.
                    if family == Some("Rust")
                        && doc_example(
                            index,
                            texts,
                            doc_includes,
                            &path,
                            line,
                            true,
                            run_ignored,
                            &format!("its example names {word} at {path}:{line}"),
                            docs,
                        )
                    {
                        continue;
                    }
                    // Names only count within one language.
                    if language_family(index, &path) != family {
                        continue;
                    }
                    if let Some(test) = enclosing_test(index, &path, line)
                        && test != id
                    {
                        seed.tests.entry(test).or_insert(Hit {
                            hops: 1,
                            possible: true,
                            why: format!("names {word} at {path}:{line}"),
                        });
                        continue;
                    }
                    let around = enclosing(index, &path, line);
                    let scope = around.is_none_or(|enclosing| {
                        matches!(definitions[enclosing].kind.as_str(), "file" | "module")
                    });
                    if family == Some("JavaScript") && is_any_test_file(&path) && scope {
                        // JavaScript tests are calls, not definitions: the file is the unit.
                        seed.files.entry(path.clone()).or_insert(Hit {
                            hops: 1,
                            possible: true,
                            why: format!("names {word} at {path}:{line}"),
                        });
                    } else if let Some(user) = around
                        && !scope
                        && user != id
                        && !definitions[user].test
                        && definitions[user].kind != "import"
                        && !seed.dependents.contains_key(&user)
                        && texts.line(&path, line).is_some_and(|text| {
                            !comment_only(text)
                                && (family == Some("Ruby") || used_as(text, word, &definition.kind))
                        })
                    {
                        // Code that uses the symbol without an indexed link,
                        // such as inside `write!`: a possible dependent.
                        seed.dependents.insert(user, 1);
                        further
                            .entry(user)
                            .or_insert_with(|| format!("names {word} at {path}:{line}"));
                    }
                }
            }
            None => seed.capped = Some(word.to_owned()),
        }
    }
    // A trait method reached on the way, such as `fmt` calling the change, is
    // traced through its type too, since its callers are implicit.
    for &dependent in seed.dependents.keys() {
        if let Some(type_id) = implicit_type(index, dependent, true) {
            further
                .entry(type_id)
                .or_insert_with(|| implicitly(definitions, dependent, type_id));
        }
    }
    let mut started = started_nodes;
    for _ in 0..8 {
        further.retain(|start, _| started.insert(*start));
        if further.is_empty() {
            break;
        }
        let starts: Vec<usize> = further.keys().copied().collect();
        let reached = walk(index, &starts, DEPTH);
        if walk_capped(&reached) {
            seed.capped = Some(name(&definitions[starts[0]]).to_owned());
        }
        let known: HashSet<usize> = seed.dependents.keys().copied().collect();
        collect(index, &reached, &further, true, &mut seed);
        further.clear();
        for &dependent in seed.dependents.keys() {
            if !known.contains(&dependent)
                && let Some(type_id) = implicit_type(index, dependent, true)
                && !started.contains(&type_id)
            {
                further
                    .entry(type_id)
                    .or_insert_with(|| implicitly(definitions, dependent, type_id));
            }
        }
    }
    further.retain(|start, _| !started.contains(start));
    if !further.is_empty() {
        seed.capped = Some(word.to_owned());
    }
    seed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RustModuleForm {
    Inline,
    External,
}

#[derive(Clone, Debug)]
struct RustModuleHeader {
    form: RustModuleForm,
    cfg_test: bool,
    path_attr: Option<String>,
}

#[derive(Clone, Debug)]
struct RustModuleInfo {
    files: BTreeSet<String>,
    members: Vec<usize>,
}

struct RustLexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> RustLexer<'a> {
    fn new(src: &'a str, start_line: usize) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: start_line,
        }
    }

    fn advance_char(&mut self) {
        if let Some(ch) = self.src[self.pos..].chars().next() {
            if ch == '\n' {
                self.line += 1;
            }
            self.pos += ch.len_utf8();
        }
    }

    fn skip_trivia(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                if b == b'\n' {
                    self.line += 1;
                }
                self.pos += 1;
                continue;
            }
            if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'*') {
                self.pos += 2;
                let mut depth = 1usize;
                while self.pos < self.bytes.len() && depth > 0 {
                    if self.bytes.get(self.pos..self.pos + 2) == Some(b"/*") {
                        depth += 1;
                        self.pos += 2;
                    } else if self.bytes.get(self.pos..self.pos + 2) == Some(b"*/") {
                        depth -= 1;
                        self.pos += 2;
                    } else {
                        if self.bytes[self.pos] == b'\n' {
                            self.line += 1;
                        }
                        self.pos += 1;
                    }
                }
                continue;
            }
            if b >= 0x80
                && let Some(ch) = self.src[self.pos..].chars().next()
                && ch.is_whitespace()
            {
                self.pos += ch.len_utf8();
                continue;
            }
            break;
        }
    }

    /// Consumes a Rust string, raw string, byte/C string, or character/byte
    /// literal starting at `self.pos`. Leaves lifetimes like `'a` untouched.
    fn skip_string_or_char(&mut self) -> bool {
        if self.skip_raw_string().is_some() || self.skip_quoted_string().is_some() {
            return true;
        }
        let quote_at = match self.bytes.get(self.pos) {
            Some(b'\'') => self.pos,
            Some(b'b') if self.bytes.get(self.pos + 1) == Some(&b'\'') => self.pos + 1,
            _ => return false,
        };
        let after = quote_at + 1;
        if after >= self.bytes.len() {
            return false;
        }
        if self.bytes[after] == b'\\' {
            let mut i = after + 1;
            if i < self.bytes.len() {
                i += 1;
            }
            let limit = (after + 14).min(self.bytes.len());
            while i < limit && self.bytes[i] != b'\n' {
                if self.bytes[i] == b'\'' {
                    self.pos = i + 1;
                    return true;
                }
                i += 1;
            }
            return false;
        }
        if let Some(ch) = self.src[after..].chars().next()
            && ch != '\n'
            && ch != '\''
            && self.bytes.get(after + ch.len_utf8()) == Some(&b'\'')
        {
            self.pos = after + ch.len_utf8() + 1;
            return true;
        }
        false
    }

    fn skip_raw_string(&mut self) -> Option<&'a str> {
        let prefix_len = match self.bytes.get(self.pos) {
            Some(b'r') => 1,
            Some(b'b' | b'c') if self.bytes.get(self.pos + 1) == Some(&b'r') => 2,
            _ => return None,
        };
        let mut i = self.pos + prefix_len;
        let mut hashes = 0usize;
        while i < self.bytes.len() && self.bytes[i] == b'#' {
            hashes += 1;
            i += 1;
        }
        if self.bytes.get(i) != Some(&b'"') {
            return None;
        }
        let content_start = i + 1;
        self.pos = content_start;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'"' {
                let mut h = 0usize;
                while h < hashes && self.bytes.get(self.pos + 1 + h) == Some(&b'#') {
                    h += 1;
                }
                if h == hashes {
                    let content_end = self.pos;
                    self.pos += 1 + hashes;
                    return Some(&self.src[content_start..content_end]);
                }
            }
            if self.bytes[self.pos] == b'\n' {
                self.line += 1;
            }
            self.pos += 1;
        }
        Some(&self.src[content_start..])
    }

    fn skip_quoted_string(&mut self) -> Option<&'a str> {
        let quote_at = match self.bytes.get(self.pos) {
            Some(b'"') => self.pos,
            Some(b'b' | b'c') if self.bytes.get(self.pos + 1) == Some(&b'"') => self.pos + 1,
            _ => return None,
        };
        let content_start = quote_at + 1;
        self.pos = content_start;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'\\' => {
                    self.pos += 1;
                    if self.pos < self.bytes.len() {
                        if self.bytes[self.pos] == b'\n' {
                            self.line += 1;
                        }
                        self.pos += 1;
                    }
                }
                b'"' => {
                    let content_end = self.pos;
                    self.pos += 1;
                    return Some(&self.src[content_start..content_end]);
                }
                b'\n' => {
                    self.line += 1;
                    self.pos += 1;
                }
                _ => self.pos += 1,
            }
        }
        Some(&self.src[content_start..])
    }

    fn consume_balanced(&mut self, open: u8, close: u8) -> Option<&'a str> {
        if self.bytes.get(self.pos) != Some(&open) {
            return None;
        }
        self.pos += 1;
        let inner_start = self.pos;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            self.skip_trivia();
            if self.pos >= self.bytes.len() {
                return None;
            }
            if self.skip_string_or_char() {
                continue;
            }
            let b = self.bytes[self.pos];
            if b == open {
                depth += 1;
                self.pos += 1;
            } else if b == close {
                depth -= 1;
                if depth == 0 {
                    let inner_end = self.pos;
                    self.pos += 1;
                    return Some(&self.src[inner_start..inner_end]);
                }
                self.pos += 1;
            } else {
                self.advance_char();
            }
        }
        None
    }

    fn read_ident(&mut self) -> Option<(&'a str, usize)> {
        let start_line = self.line;
        let mut start = self.pos;
        if self.bytes.get(start..start + 2) == Some(b"r#")
            && self.src[start + 2..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
        {
            start += 2;
        }
        let first = self.src[start..].chars().next()?;
        if !(first.is_alphabetic() || first == '_') {
            return None;
        }
        let mut end = start + first.len_utf8();
        while let Some(ch) = self.src[end..].chars().next() {
            if is_ident(ch) {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos = end;
        Some((&self.src[start..end], start_line))
    }
}

/// Strips `//` and nested `/* ... */` comments outside strings/chars.
fn strip_rust_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut lexer = RustLexer::new(src, 1);
    while lexer.pos < lexer.bytes.len() {
        let before = lexer.pos;
        if lexer.bytes.get(lexer.pos..lexer.pos + 2) == Some(b"//")
            || lexer.bytes.get(lexer.pos..lexer.pos + 2) == Some(b"/*")
        {
            lexer.skip_trivia();
            out.push(' ');
            continue;
        }
        if lexer.skip_string_or_char() {
            out.push_str(&src[before..lexer.pos]);
            continue;
        }
        lexer.advance_char();
        out.push_str(&src[before..lexer.pos]);
    }
    out
}

/// Returns the inner slice when `s` is a single balanced `(...)` group spanning
/// the whole string.
fn unwrap_balanced_parens(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    if !trimmed.starts_with('(') {
        return None;
    }
    let mut lexer = RustLexer::new(trimmed, 1);
    let inner = lexer.consume_balanced(b'(', b')')?;
    lexer.skip_trivia();
    (lexer.pos == lexer.bytes.len()).then_some(inner)
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut lexer = RustLexer::new(s, 1);
    let mut depth = 0usize;
    let mut start = 0usize;
    while lexer.pos < lexer.bytes.len() {
        if lexer.skip_string_or_char() {
            continue;
        }
        match lexer.bytes[lexer.pos] {
            b'(' | b'[' | b'{' => {
                depth += 1;
                lexer.pos += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                lexer.pos += 1;
            }
            b',' if depth == 0 => {
                let piece = s[start..lexer.pos].trim();
                if !piece.is_empty() {
                    parts.push(piece);
                }
                lexer.pos += 1;
                start = lexer.pos;
            }
            _ => lexer.advance_char(),
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Whether a `cfg(...)` predicate strictly implies `cfg(test)`: `test`,
/// `all(..., test, ...)`, or `any(p1, p2, ...)` where every branch implies
/// `cfg(test)`. Rejects `not(test)` and mixed `any(test, feature = "...")`.
fn is_cfg_test_predicate(pred: &str) -> bool {
    let s = pred.trim();
    if s == "test" {
        return true;
    }
    if let Some(rest) = s.strip_prefix("all")
        && let Some(inner) = unwrap_balanced_parens(rest)
    {
        let args = split_top_level_commas(inner);
        return !args.is_empty() && args.iter().any(|arg| is_cfg_test_predicate(arg));
    }
    if let Some(rest) = s.strip_prefix("any")
        && let Some(inner) = unwrap_balanced_parens(rest)
    {
        let args = split_top_level_commas(inner);
        return !args.is_empty() && args.iter().all(|arg| is_cfg_test_predicate(arg));
    }
    false
}

/// Whether the inner text of an outer `#[...]` attribute is a strict
/// `#[cfg(test)]` (or `#[cfg(all(test, ...))]`) gate.
fn is_cfg_test_attr(attr: &str) -> bool {
    let cleaned = strip_rust_comments(attr);
    let mut s = cleaned.trim();
    if let Some(rest) = s.strip_prefix("::") {
        s = rest.trim_start();
    }
    for prefix in ["core", "std"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix("::") {
                s = rest.trim_start();
                break;
            }
        }
    }
    let Some(rest) = s.strip_prefix("cfg") else {
        return false;
    };
    let Some(inner) = unwrap_balanced_parens(rest) else {
        return false;
    };
    is_cfg_test_predicate(inner)
}

/// Extracts the string value of a `#[path = "..."]` attribute's inner text.
fn extract_path_attr(attr: &str) -> Option<String> {
    let mut lexer = RustLexer::new(attr, 1);
    lexer.skip_trivia();
    let (ident, _) = lexer.read_ident()?;
    if ident != "path" {
        return None;
    }
    lexer.skip_trivia();
    if lexer.bytes.get(lexer.pos) != Some(&b'=') {
        return None;
    }
    lexer.pos += 1;
    lexer.skip_trivia();
    let value = if let Some(raw) = lexer.skip_raw_string() {
        raw.to_owned()
    } else if let Some(quoted) = lexer.skip_quoted_string() {
        let mut out = String::with_capacity(quoted.len());
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            if c == '\\'
                && let Some(escaped) = chars.next()
            {
                match escaped {
                    '\\' | '"' | '\'' => out.push(escaped),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        return None;
    };
    lexer.skip_trivia();
    (lexer.pos == lexer.bytes.len()).then_some(value)
}

/// Inspects a Rust `module` definition's source text to classify inline
/// (`mod foo { ... }`) vs file-backed (`mod foo;`), detect strict
/// `#[cfg(test)]` attributes, and read any `#[path = "..."]` override.
fn rust_module_header(texts: &mut Texts, def: &Definition) -> Option<RustModuleHeader> {
    if !is_rust_module(def) {
        return None;
    }
    let slice = texts.line_range(&def.location.file, def.location.start, def.location.end)?;
    let target_name = short(def);
    let mut lexer = RustLexer::new(slice, def.location.start);
    let mut attrs = Vec::<&str>::new();
    while lexer.pos < lexer.bytes.len() {
        lexer.skip_trivia();
        if lexer.pos >= lexer.bytes.len() {
            break;
        }
        if lexer.skip_string_or_char() {
            continue;
        }
        match lexer.bytes[lexer.pos] {
            b'#' => {
                lexer.pos += 1;
                lexer.skip_trivia();
                if lexer.bytes.get(lexer.pos) == Some(&b'!') {
                    lexer.pos += 1;
                    lexer.skip_trivia();
                    let _ = lexer.consume_balanced(b'[', b']');
                } else if let Some(inner) = lexer.consume_balanced(b'[', b']') {
                    attrs.push(inner);
                }
            }
            b';' | b'{' | b'}' => {
                attrs.clear();
                lexer.pos += 1;
            }
            b'(' => {
                let _ = lexer.consume_balanced(b'(', b')');
            }
            b'[' => {
                let _ = lexer.consume_balanced(b'[', b']');
            }
            _ => {
                if let Some((ident, _)) = lexer.read_ident() {
                    if ident == "mod" {
                        lexer.skip_trivia();
                        if let Some((mod_ident, mod_line)) = lexer.read_ident()
                            && mod_ident == target_name
                            && mod_line == def.declaration
                        {
                            lexer.skip_trivia();
                            let form = match lexer.bytes.get(lexer.pos) {
                                Some(b'{') => RustModuleForm::Inline,
                                Some(b';') => RustModuleForm::External,
                                _ => return None,
                            };
                            let cfg_test = attrs.iter().any(|attr| is_cfg_test_attr(attr));
                            let path_attr =
                                attrs.iter().rev().find_map(|attr| extract_path_attr(attr));
                            return Some(RustModuleHeader {
                                form,
                                cfg_test,
                                path_attr,
                            });
                        }
                    }
                } else {
                    lexer.advance_char();
                }
            }
        }
    }
    None
}

/// Whether a Rust definition carries a `pub` visibility modifier.
fn is_pub_rust_item(texts: &mut Texts, def: &Definition) -> bool {
    if !def.location.file.ends_with(".rs") {
        return false;
    }
    let Some(slice) = texts.line_range(&def.location.file, def.location.start, def.declaration)
    else {
        return false;
    };
    let mut lexer = RustLexer::new(slice, def.location.start);
    let mut seen_pub = false;
    while lexer.pos < lexer.bytes.len() {
        lexer.skip_trivia();
        if lexer.pos >= lexer.bytes.len() {
            break;
        }
        if lexer.skip_string_or_char() {
            continue;
        }
        match lexer.bytes[lexer.pos] {
            b'#' => {
                lexer.pos += 1;
                lexer.skip_trivia();
                if lexer.bytes.get(lexer.pos) == Some(&b'!') {
                    lexer.pos += 1;
                    lexer.skip_trivia();
                }
                let _ = lexer.consume_balanced(b'[', b']');
            }
            b';' | b'{' | b'}' => {
                seen_pub = false;
                lexer.pos += 1;
            }
            b'(' => {
                let _ = lexer.consume_balanced(b'(', b')');
            }
            b'[' => {
                let _ = lexer.consume_balanced(b'[', b']');
            }
            _ => {
                if let Some((ident, ident_line)) = lexer.read_ident() {
                    if ident == "pub" {
                        seen_pub = true;
                    } else if ident_line == def.declaration && ident == short(def) {
                        return seen_pub;
                    }
                } else {
                    lexer.advance_char();
                }
            }
        }
    }
    seen_pub
}

/// Finds all file-backed `mod <mod_name>;` declarations in `text` and returns
/// each declaration's optional `#[path = "..."]` value.
fn find_external_rust_mod_paths(text: &str, mod_name: &str) -> Vec<Option<String>> {
    let mut found = Vec::new();
    let mut lexer = RustLexer::new(text, 1);
    let mut attrs = Vec::<&str>::new();
    while lexer.pos < lexer.bytes.len() {
        lexer.skip_trivia();
        if lexer.pos >= lexer.bytes.len() {
            break;
        }
        if lexer.skip_string_or_char() {
            continue;
        }
        match lexer.bytes[lexer.pos] {
            b'#' => {
                lexer.pos += 1;
                lexer.skip_trivia();
                if lexer.bytes.get(lexer.pos) == Some(&b'!') {
                    lexer.pos += 1;
                    lexer.skip_trivia();
                    let _ = lexer.consume_balanced(b'[', b']');
                } else if let Some(inner) = lexer.consume_balanced(b'[', b']') {
                    attrs.push(inner);
                }
            }
            b';' | b'{' | b'}' => {
                attrs.clear();
                lexer.pos += 1;
            }
            b'(' => {
                let _ = lexer.consume_balanced(b'(', b')');
            }
            b'[' => {
                let _ = lexer.consume_balanced(b'[', b']');
            }
            _ => {
                if let Some((ident, _)) = lexer.read_ident() {
                    if ident == "mod" {
                        lexer.skip_trivia();
                        if let Some((name_ident, _)) = lexer.read_ident()
                            && name_ident == mod_name
                        {
                            lexer.skip_trivia();
                            if lexer.bytes.get(lexer.pos) == Some(&b';') {
                                let path_attr =
                                    attrs.iter().rev().find_map(|attr| extract_path_attr(attr));
                                found.push(path_attr);
                                attrs.clear();
                                lexer.pos += 1;
                            }
                        }
                    }
                } else {
                    lexer.advance_char();
                }
            }
        }
    }
    found
}

/// Detects `pub use` (or `pub extern crate`) statements outside `#[cfg(test)]`
/// blocks in `files` that re-export items from outside the module itself.
fn find_external_pub_use(
    texts: &mut Texts,
    files: &BTreeSet<String>,
    internal_submods: &HashSet<&str>,
) -> Option<String> {
    for file in files {
        let Some(text) = texts.get(file).map(str::to_owned) else {
            continue;
        };
        let mut lexer = RustLexer::new(&text, 1);
        let mut attrs = Vec::<&str>::new();
        let mut cfg_test_stack = Vec::<bool>::new();
        while lexer.pos < lexer.bytes.len() {
            lexer.skip_trivia();
            if lexer.pos >= lexer.bytes.len() {
                break;
            }
            if lexer.skip_string_or_char() {
                continue;
            }
            let in_cfg_test = cfg_test_stack.last().copied().unwrap_or(false);
            match lexer.bytes[lexer.pos] {
                b'#' => {
                    lexer.pos += 1;
                    lexer.skip_trivia();
                    if lexer.bytes.get(lexer.pos) == Some(&b'!') {
                        lexer.pos += 1;
                        lexer.skip_trivia();
                        let _ = lexer.consume_balanced(b'[', b']');
                    } else if let Some(inner) = lexer.consume_balanced(b'[', b']') {
                        attrs.push(inner);
                    }
                }
                b'{' => {
                    let block_cfg_test =
                        in_cfg_test || attrs.iter().any(|attr| is_cfg_test_attr(attr));
                    cfg_test_stack.push(block_cfg_test);
                    attrs.clear();
                    lexer.pos += 1;
                }
                b'}' => {
                    cfg_test_stack.pop();
                    attrs.clear();
                    lexer.pos += 1;
                }
                b';' => {
                    attrs.clear();
                    lexer.pos += 1;
                }
                b'(' => {
                    let _ = lexer.consume_balanced(b'(', b')');
                }
                b'[' => {
                    let _ = lexer.consume_balanced(b'[', b']');
                }
                _ => {
                    if let Some((ident, _)) = lexer.read_ident() {
                        if ident == "pub"
                            && !in_cfg_test
                            && !attrs.iter().any(|attr| is_cfg_test_attr(attr))
                        {
                            lexer.skip_trivia();
                            if lexer.bytes.get(lexer.pos) == Some(&b'(') {
                                let _ = lexer.consume_balanced(b'(', b')');
                                lexer.skip_trivia();
                            }
                            if let Some((kw, _)) = lexer.read_ident() {
                                if kw == "extern" {
                                    lexer.skip_trivia();
                                    if lexer.read_ident().is_some_and(|(w, _)| w == "crate") {
                                        return Some(file.clone());
                                    }
                                } else if kw == "use" {
                                    lexer.skip_trivia();
                                    if matches!(lexer.bytes.get(lexer.pos), Some(b':' | b'{')) {
                                        return Some(file.clone());
                                    }
                                    let Some((first, _)) = lexer.read_ident() else {
                                        return Some(file.clone());
                                    };
                                    if first != "self" && !internal_submods.contains(first) {
                                        return Some(file.clone());
                                    }
                                }
                            }
                        }
                    } else {
                        lexer.advance_char();
                    }
                }
            }
        }
    }
    None
}

fn normalize_rel_path(path: &Path) -> Option<String> {
    let mut parts = Vec::<String>::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            Component::CurDir => {}
            Component::ParentDir if parts.pop().is_some() => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

struct RustModuleIndex {
    by_qualified: HashMap<String, Vec<usize>>,
    headers: HashMap<usize, Option<RustModuleHeader>>,
}

impl RustModuleIndex {
    fn build(index: &Index) -> Self {
        let mut by_qualified = HashMap::<String, Vec<usize>>::new();
        for (id, def) in index.definitions.iter().enumerate() {
            if is_rust_module(def) {
                by_qualified
                    .entry(def.qualified.clone())
                    .or_default()
                    .push(id);
            }
        }
        Self {
            by_qualified,
            headers: HashMap::new(),
        }
    }

    fn header(
        &mut self,
        index: &Index,
        texts: &mut Texts,
        mod_id: usize,
    ) -> Option<RustModuleHeader> {
        if let Some(cached) = self.headers.get(&mod_id) {
            return cached.clone();
        }
        let parsed = rust_module_header(texts, &index.definitions[mod_id]);
        self.headers.insert(mod_id, parsed.clone());
        parsed
    }

    /// Whether `def_id` is a `#[cfg(test)]` Rust module or is nested inside one
    /// (inline or file-backed).
    fn is_under_cfg_test(&mut self, index: &Index, texts: &mut Texts, def_id: usize) -> bool {
        let def = &index.definitions[def_id];
        if !def.location.file.ends_with(".rs") {
            return false;
        }
        if is_rust_module(def)
            && self
                .header(index, texts, def_id)
                .is_some_and(|hdr| hdr.cfg_test)
        {
            return true;
        }
        let mut cur = def.qualified.as_str();
        while let Some((prefix, _)) = cur.rsplit_once("::") {
            cur = prefix;
            let Some(candidates) = self.by_qualified.get(prefix).cloned() else {
                continue;
            };
            let mut external_found = false;
            let mut all_external_cfg_test = true;
            for anc_id in candidates {
                if anc_id == def_id {
                    continue;
                }
                let anc = &index.definitions[anc_id];
                if anc.location.file == def.location.file {
                    if anc.location.start <= def.location.start
                        && def.location.end <= anc.location.end
                        && self
                            .header(index, texts, anc_id)
                            .is_some_and(|hdr| hdr.form == RustModuleForm::Inline && hdr.cfg_test)
                    {
                        return true;
                    }
                } else if let Some(hdr) = self.header(index, texts, anc_id)
                    && hdr.form == RustModuleForm::External
                {
                    external_found = true;
                    all_external_cfg_test &= hdr.cfg_test;
                }
            }
            if external_found && all_external_cfg_test {
                return true;
            }
        }
        false
    }

    /// Resolves a file-backed Rust `mod foo;` declaration to its backing files
    /// and member definitions (matching `Index::rust_module_info`). Fails closed
    /// (`None`) if any backing file has a parse error or is unindexed.
    fn external_info(
        &mut self,
        index: &Index,
        texts: &mut Texts,
        mod_id: usize,
    ) -> Option<RustModuleInfo> {
        let def = index.definitions.get(mod_id)?;
        if !is_rust_module(def) {
            return None;
        }
        let hdr = self.header(index, texts, mod_id)?;
        if hdr.form != RustModuleForm::External {
            return None;
        }
        let decl_file = def.location.file.as_str();
        let prefix = format!("{}::", def.qualified);

        // Sanity guard: inline modules define members inside their own span.
        let same_file_in_span = index.at(&Location {
            file: decl_file.to_owned(),
            start: def.location.start,
            end: def.location.end,
        });
        if same_file_in_span.into_iter().any(|other_id| {
            if other_id == mod_id {
                return false;
            }
            let other = &index.definitions[other_id];
            other.location.start >= def.location.start
                && other.location.end <= def.location.end
                && other.qualified.starts_with(&prefix)
        }) {
            return None;
        }

        let mod_name = def.qualified.rsplit("::").next()?;
        let decl_path = Path::new(decl_file);
        let decl_dir = decl_path.parent().unwrap_or(Path::new(""));
        let decl_name = decl_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let decl_stem = decl_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

        let mut members = Vec::new();
        let mut files = BTreeSet::new();
        for (cand_id, cand) in index.definitions.iter().enumerate() {
            if cand_id == mod_id || cand.location.file == decl_file {
                continue;
            }
            if cand.qualified.starts_with(&prefix) {
                members.push(cand_id);
                files.insert(cand.location.file.clone());
            }
        }

        let is_root_like = matches!(decl_name, "lib.rs" | "main.rs" | "mod.rs");
        let primary_candidates = if is_root_like {
            vec![
                decl_dir.join(format!("{mod_name}.rs")),
                decl_dir.join(mod_name).join("mod.rs"),
            ]
        } else {
            vec![
                decl_dir.join(decl_stem).join(format!("{mod_name}.rs")),
                decl_dir.join(decl_stem).join(mod_name).join("mod.rs"),
            ]
        };
        let fallback_candidates = if is_root_like {
            Vec::new()
        } else {
            vec![
                decl_dir.join(format!("{mod_name}.rs")),
                decl_dir.join(mod_name).join("mod.rs"),
            ]
        };

        let mut root_file = primary_candidates
            .iter()
            .filter_map(|path| normalize_rel_path(path))
            .find(|cand| {
                cand != decl_file
                    && index.files.contains_key(cand)
                    && (files.contains(cand)
                        || index
                            .at(&Location {
                                file: cand.clone(),
                                start: 1,
                                end: usize::MAX,
                            })
                            .is_empty())
            });
        if root_file.is_none() {
            root_file = fallback_candidates
                .iter()
                .filter_map(|path| normalize_rel_path(path))
                .find(|cand| cand != decl_file && files.contains(cand));
        }
        if root_file.is_none() && !files.is_empty() {
            let mut direct_files = BTreeSet::new();
            for &member_id in &members {
                let member = &index.definitions[member_id];
                if member
                    .qualified
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains("::"))
                {
                    direct_files.insert(member.location.file.as_str());
                }
            }
            root_file = direct_files
                .iter()
                .copied()
                .min_by_key(|file| (file.matches('/').count(), file.len(), *file))
                .or_else(|| {
                    files
                        .iter()
                        .map(String::as_str)
                        .min_by_key(|file| (file.matches('/').count(), file.len(), *file))
                })
                .map(str::to_owned);
        }

        let root_file = root_file?;
        files.insert(root_file);
        if files
            .iter()
            .any(|file| !index.files.contains_key(file) || index.errors.contains_key(file))
        {
            return None;
        }
        Some(RustModuleInfo { files, members })
    }

    /// Collects all definitions inside an inline Rust `mod foo { ... }` block,
    /// including members of any nested file-backed submodules. Fails closed
    /// (`None`) if a nested file-backed submodule cannot be resolved cleanly.
    fn inline_info(
        &mut self,
        index: &Index,
        texts: &mut Texts,
        mod_id: usize,
    ) -> Option<RustModuleInfo> {
        let def = index.definitions.get(mod_id)?;
        let hdr = self.header(index, texts, mod_id)?;
        if hdr.form != RustModuleForm::Inline {
            return None;
        }
        let decl_file = def.location.file.as_str();
        let prefix = format!("{}::", def.qualified);
        let mut files = BTreeSet::from([decl_file.to_owned()]);
        let mut members_set = BTreeSet::new();
        let mut external_children = Vec::new();
        for other_id in index.at(&Location {
            file: decl_file.to_owned(),
            start: def.location.start,
            end: def.location.end,
        }) {
            if other_id == mod_id {
                continue;
            }
            let other = &index.definitions[other_id];
            if other.location.start >= def.location.start
                && other.location.end <= def.location.end
                && other.qualified.starts_with(&prefix)
            {
                members_set.insert(other_id);
                if is_rust_module(other)
                    && self
                        .header(index, texts, other_id)
                        .is_some_and(|h| h.form == RustModuleForm::External)
                {
                    external_children.push(other_id);
                }
            }
        }
        for child_id in external_children {
            let child_info = self.external_info(index, texts, child_id)?;
            files.extend(child_info.files);
            members_set.extend(child_info.members);
        }
        Some(RustModuleInfo {
            files,
            members: members_set.into_iter().collect(),
        })
    }
}

fn merge_seed_reach(into: &mut Seed, from: &Seed) {
    for (&tid, hit) in &from.tests {
        insert_better_hit(
            &mut into.tests,
            tid,
            Hit {
                hops: hit.hops,
                possible: hit.possible,
                why: hit.why.clone(),
            },
        );
    }
    for (file, hit) in &from.files {
        insert_better_hit(
            &mut into.files,
            file.clone(),
            Hit {
                hops: hit.hops,
                possible: hit.possible,
                why: hit.why.clone(),
            },
        );
    }
    for (&dep, &dist) in &from.dependents {
        let entry = into.dependents.entry(dep).or_insert(dist);
        *entry = (*entry).min(dist);
    }
    into.exact_dependents
        .extend(from.exact_dependents.iter().copied());
    if into.capped.is_none() && from.capped.is_some() {
        into.capped = from.capped.clone();
    }
}

/// Checks whether a non-test helper inside a `#[cfg(test)]` module is used
/// outside the module; if so, requires external reaching tests unless the
/// helper is already its own `rules == true` seed.
fn check_cfg_test_helper(
    member_id: usize,
    member_seed: &Seed,
    member_set: &HashSet<usize>,
    module_files: &BTreeSet<String>,
    own_rules_seed: bool,
    seed: &mut Seed,
) {
    merge_seed_reach(seed, member_seed);
    if own_rules_seed {
        return;
    }
    let has_external_dep = member_seed
        .dependents
        .keys()
        .any(|dep| !member_set.contains(dep))
        || member_seed
            .tests
            .keys()
            .any(|tid| !member_set.contains(tid))
        || member_seed
            .files
            .keys()
            .any(|file| !module_files.contains(file));
    if !has_external_dep {
        return;
    }
    let ext_tests: BTreeMap<usize, bool> = member_seed
        .tests
        .iter()
        .filter(|(tid, _)| !member_set.contains(tid))
        .map(|(&tid, hit)| (tid, hit.possible))
        .collect();
    let ext_files: BTreeMap<String, bool> = member_seed
        .files
        .iter()
        .filter(|(file, _)| !module_files.contains(*file))
        .map(|(file, hit)| (file.clone(), hit.possible))
        .collect();
    seed.module_checks.push(ModuleMemberCheck {
        id: member_id,
        tests: ext_tests,
        files: ext_files,
    });
}

#[allow(clippy::too_many_arguments)]
fn expand_rust_module_seed(
    workspace: &Workspace,
    index: &Index,
    texts: &mut Texts,
    doc_includes: &DocIncludes,
    name_cache: &mut BTreeMap<String, Option<Vec<(String, usize)>>>,
    committed: &mut BTreeMap<String, Option<String>>,
    docs: &mut DocHits,
    run_ignored: bool,
    rev: &str,
    seeds: &[Seed],
    seed_ids: &HashMap<usize, usize>,
    rust_mods: &mut RustModuleIndex,
    id: usize,
    seed: &mut Seed,
) {
    let definitions = &index.definitions;
    let def = &definitions[id];
    let Some(hdr) = rust_mods.header(index, texts, id) else {
        return;
    };
    let is_cfg_test = rust_mods.is_under_cfg_test(index, texts, id);

    // 1. Strictly `#[cfg(test)]` Rust module (inline or file-backed).
    if is_cfg_test {
        let info = match hdr.form {
            RustModuleForm::Inline => rust_mods.inline_info(index, texts, id),
            RustModuleForm::External => rust_mods.external_info(index, texts, id),
        };
        let Some(info) = info else {
            return;
        };
        let mut test_members = Vec::new();
        let mut non_test_members = Vec::new();
        for &m in &info.members {
            if definitions[m].test {
                test_members.push(m);
            } else if definitions[m].kind != "module" {
                non_test_members.push(m);
            }
        }
        // A `#[cfg(test)]` module with zero `#[test]` functions (e.g. a shared
        // test-helper module) stays conservative: it must reach real tests or
        // fall back.
        if test_members.is_empty() {
            return;
        }
        if hdr.form == RustModuleForm::External {
            let decl_file = &def.location.file;
            let before = committed
                .entry(decl_file.clone())
                .or_insert_with(|| {
                    git_text_raw(workspace, &["show", &format!("{rev}:./{decl_file}")])
                })
                .as_deref();
            if let Some(before_text) = before {
                let base_paths = find_external_rust_mod_paths(before_text, short(def));
                if !base_paths.is_empty() && !base_paths.contains(&hdr.path_attr) {
                    seed.module_fallback = Some(Reason::new(
                        "module-path",
                        format!(
                            "{} ({}) changed #[path]; previous backing module cannot be traced",
                            name(def),
                            def.location
                        ),
                    ));
                }
            }
        }
        seed.cfg_test_container = true;
        let mod_name = name(def).to_owned();
        for &t in &test_members {
            insert_better_hit(
                &mut seed.tests,
                t,
                Hit {
                    hops: 1,
                    possible: false,
                    why: format!("test inside changed module {mod_name}"),
                },
            );
        }
        let mut member_set: HashSet<usize> = info.members.iter().copied().collect();
        member_set.insert(id);
        for &m in &non_test_members {
            if let Some(&pos) = seed_ids.get(&m) {
                check_cfg_test_helper(
                    m,
                    &seeds[pos],
                    &member_set,
                    &info.files,
                    seeds[pos].rules,
                    seed,
                );
            } else {
                let is_pub = is_pub_rust_item(texts, &definitions[m]);
                let member_seed = walk_seed(
                    index,
                    texts,
                    doc_includes,
                    name_cache,
                    docs,
                    run_ignored,
                    m,
                    is_pub,
                );
                check_cfg_test_helper(m, &member_seed, &member_set, &info.files, false, seed);
            }
        }
        return;
    }

    // 2. Non-`#[cfg(test)]` file-backed Rust `mod foo;` declaration.
    if hdr.form != RustModuleForm::External {
        return;
    }
    let Some(info) = rust_mods.external_info(index, texts, id) else {
        return;
    };
    if info.members.is_empty() {
        return;
    }

    let decl_file = &def.location.file;
    let before_paths = committed
        .entry(decl_file.clone())
        .or_insert_with(|| git_text_raw(workspace, &["show", &format!("{rev}:./{decl_file}")]))
        .as_deref()
        .map(|text| find_external_rust_mod_paths(text, short(def)))
        .unwrap_or_default();
    if !before_paths.is_empty() {
        if !before_paths.contains(&hdr.path_attr) {
            seed.module_fallback = Some(Reason::new(
                "module-path",
                format!(
                    "{} ({}) changed #[path]; previous backing module cannot be traced",
                    name(def),
                    def.location
                ),
            ));
        } else {
            let internal_submods: HashSet<&str> = info
                .members
                .iter()
                .filter(|&&m| definitions[m].kind == "module")
                .map(|&m| short(&definitions[m]))
                .collect();
            if let Some(reexport_file) =
                find_external_pub_use(texts, &info.files, &internal_submods)
            {
                seed.module_fallback = Some(Reason::new(
                    "reexport",
                    format!(
                        "{} ({}) re-exports external items via pub use in {reexport_file}",
                        name(def),
                        def.location
                    ),
                ));
            }
        }
    }

    let mut in_module_tests = Vec::new();
    let mut prod_members = Vec::new();
    let mut test_only_members = Vec::new();
    for &m in &info.members {
        if definitions[m].test {
            in_module_tests.push(m);
        } else if definitions[m].kind == "module" {
            continue;
        } else if rust_mods.is_under_cfg_test(index, texts, m) {
            test_only_members.push(m);
        } else {
            prod_members.push(m);
        }
    }
    let mod_name = name(def).to_owned();
    for &t in &in_module_tests {
        insert_better_hit(
            &mut seed.tests,
            t,
            Hit {
                hops: 1,
                possible: false,
                why: format!("test inside module {mod_name}"),
            },
        );
    }

    let prod_set: HashSet<usize> = prod_members.iter().copied().collect();
    let mut prod_reach = HashMap::<usize, (BTreeMap<usize, bool>, BTreeMap<String, bool>)>::new();
    for &m in &prod_members {
        let dist = seed.dependents.entry(m).or_insert(1);
        *dist = (*dist).min(1);
        seed.exact_dependents.insert(m);
        let record = |ms: &Seed| {
            (
                ms.tests
                    .iter()
                    .map(|(&tid, hit)| (tid, hit.possible))
                    .collect::<BTreeMap<usize, bool>>(),
                ms.files
                    .iter()
                    .map(|(f, hit)| (f.clone(), hit.possible))
                    .collect::<BTreeMap<String, bool>>(),
            )
        };
        if let Some(&pos) = seed_ids.get(&m) {
            merge_seed_reach(seed, &seeds[pos]);
            prod_reach.insert(m, record(&seeds[pos]));
        } else {
            let member_seed = walk_seed(
                index,
                texts,
                doc_includes,
                name_cache,
                docs,
                run_ignored,
                m,
                true,
            );
            merge_seed_reach(seed, &member_seed);
            prod_reach.insert(m, record(&member_seed));
        }
    }

    // Type definitions (`struct`, `enum`, `trait`, `union`) are also exercised
    // by tests reaching their owned methods/associated items in the same module.
    let type_members: Vec<(usize, String)> = prod_members
        .iter()
        .copied()
        .filter(|&m| {
            matches!(
                definitions[m].kind.as_str(),
                "struct" | "enum" | "trait" | "union"
            )
        })
        .map(|m| (m, format!("{}::", definitions[m].qualified)))
        .collect();
    for (type_id, type_prefix) in type_members {
        let mut extra_tests = Vec::new();
        let mut extra_files = Vec::new();
        for &child in &prod_members {
            if child != type_id
                && definitions[child].qualified.starts_with(&type_prefix)
                && let Some((ctests, cfiles)) = prod_reach.get(&child)
            {
                extra_tests.extend(ctests.iter().map(|(&tid, &p)| (tid, p)));
                extra_files.extend(cfiles.iter().map(|(f, &p)| (f.clone(), p)));
            }
        }
        if let Some((ttests, tfiles)) = prod_reach.get_mut(&type_id) {
            for (tid, possible) in extra_tests {
                let entry = ttests.entry(tid).or_insert(possible);
                *entry &= possible;
            }
            for (file, possible) in extra_files {
                let entry = tfiles.entry(file).or_insert(possible);
                *entry &= possible;
            }
        }
    }

    for &m in &prod_members {
        let own_rules_seed = seed_ids.get(&m).is_some_and(|&pos| seeds[pos].rules);
        let covered_by_type =
            implicit_type(index, m, false).is_some_and(|ty| prod_set.contains(&ty));
        if own_rules_seed || covered_by_type {
            continue;
        }
        let (tests, files) = prod_reach.remove(&m).unwrap_or_default();
        seed.module_checks.push(ModuleMemberCheck {
            id: m,
            tests,
            files,
        });
    }

    let mut member_set: HashSet<usize> = info.members.iter().copied().collect();
    member_set.insert(id);
    for &m in &test_only_members {
        if let Some(&pos) = seed_ids.get(&m) {
            check_cfg_test_helper(
                m,
                &seeds[pos],
                &member_set,
                &info.files,
                seeds[pos].rules,
                seed,
            );
        } else {
            let is_pub = is_pub_rust_item(texts, &definitions[m]);
            let member_seed = walk_seed(
                index,
                texts,
                doc_includes,
                name_cache,
                docs,
                run_ignored,
                m,
                is_pub,
            );
            check_cfg_test_helper(m, &member_seed, &member_set, &info.files, false, seed);
        }
    }
}

/// `macro_rules!` items in a Rust file, as (name, first line, last line).
fn macro_spans(lines: &[String]) -> Vec<(String, usize, usize)> {
    let mut spans = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at].trim_start();
        let Some(rest) = line.strip_prefix("macro_rules!") else {
            at += 1;
            continue;
        };
        let macro_name: String = rest
            .trim_start()
            .chars()
            .take_while(|&c| is_ident(c))
            .collect();
        let mut depth = 0i32;
        let mut opened = false;
        let mut end = at;
        'scan: for (offset, text) in lines.iter().enumerate().skip(at) {
            for c in text.chars() {
                match c {
                    '{' | '(' | '[' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' | ')' | ']' => depth -= 1,
                    _ => {}
                }
                if opened && depth <= 0 {
                    end = offset;
                    break 'scan;
                }
            }
            end = offset;
        }
        spans.push((macro_name, at + 1, end + 1));
        at = end + 1;
    }
    spans
}

/// Records what one walk reached into `seed`. `notes` says how each start was
/// reached, for walks that start past the changed symbol itself. With
/// `through_type`, everything the walk reaches is possible.
fn collect(
    index: &Index,
    reached: &Walk,
    notes: &BTreeMap<usize, String>,
    through_type: bool,
    seed: &mut Seed,
) {
    let definitions = &index.definitions;
    let reached_count: usize = reached.levels.iter().map(Vec::len).sum();
    let mut by_dependent = HashMap::with_capacity(reached_count);
    for level in &reached.levels {
        for reach in level {
            by_dependent.insert(reach.dependent, reach);
        }
    }
    let chain = |from: Dependent| -> (String, bool) {
        let mut links = Vec::new();
        let mut current = from;
        let mut root = None;
        let mut steps = 0usize;
        let mut all_certain_or_dispatch = !through_type;
        let mut seen = HashSet::new();
        while let Some(reach) = by_dependent.get(&current) {
            if !seen.insert(current) || steps >= DEPTH {
                all_certain_or_dispatch = false;
                break;
            }
            steps += 1;
            let dispatch = is_rust_trait_dispatch_edge(index, reach.edge);
            if reach.edge.inferred && !dispatch {
                all_certain_or_dispatch = false;
            }
            if links.len() < CHAIN {
                links.push(format!(
                    "{}{} at {} → {}",
                    if reach.edge.inferred && !dispatch {
                        "possible "
                    } else {
                        ""
                    },
                    if dispatch {
                        "trait dispatch"
                    } else {
                        relationship(reach.edge.kind)
                    },
                    reach.edge.location,
                    name(&definitions[reach.via])
                ));
            }
            root = Some(reach.via);
            current = Dependent::Symbol(reach.via);
        }
        let mut why = links.join(" · ");
        if let Some(note) = root.and_then(|root| notes.get(&root))
            && !note.is_empty()
        {
            why = format!("{note} · {why}");
        }
        (why, !all_certain_or_dispatch)
    };
    for (offset, level) in reached.levels.iter().enumerate() {
        let hops = offset + 1;
        for reach in level {
            let (why, chain_possible) = chain(reach.dependent);
            let possible = through_type || (reach.possible && chain_possible);
            match reach.dependent {
                Dependent::Symbol(id) if definitions[id].test => {
                    insert_better_hit(
                        &mut seed.tests,
                        id,
                        Hit {
                            hops,
                            possible,
                            why,
                        },
                    );
                }
                // A test file's own node: code at its top level, such as
                // JavaScript `test(...)` calls, reaches the change.
                Dependent::Symbol(id)
                    if matches!(definitions[id].kind.as_str(), "file" | "module")
                        && is_any_test_file(&definitions[id].location.file) =>
                {
                    insert_better_hit(
                        &mut seed.files,
                        definitions[id].location.file.clone(),
                        Hit {
                            hops,
                            possible,
                            why,
                        },
                    );
                }
                Dependent::Symbol(id) => {
                    let distance = seed.dependents.entry(id).or_insert(hops);
                    *distance = (*distance).min(hops);
                    if !possible {
                        seed.exact_dependents.insert(id);
                    }
                }
                Dependent::Scope(file) => {
                    if is_any_test_file(file) {
                        seed.files.entry(file.to_owned()).or_insert_with(|| Hit {
                            hops,
                            possible,
                            why,
                        });
                    }
                }
            }
        }
    }
}

/// The plan that runs a runner's base command unchanged.
fn full_plan(runner: &Runner, reasons: Vec<Reason>) -> RunnerPlan {
    RunnerPlan {
        runner: runner.kind,
        root: runner.root.clone(),
        cwd: step_cwd(runner),
        base: runner.base.clone(),
        mode: Mode::Full,
        reasons,
        unit: runner.kind.unit(),
        indexed: 0,
        selected: 0,
        targets: None,
        steps: vec![Step::new(StepKind::Full, runner.base.clone())],
        tests: Vec::new(),
        skipped: Vec::new(),
    }
}

/// Where a runner's steps run: the user's directory for a command they gave,
/// otherwise the runner root.
fn step_cwd(runner: &Runner) -> String {
    runner.cwd.clone().unwrap_or_else(|| runner.root.clone())
}

/// Applies fallback reasons: the full suite, or with `--no-fallback` the same
/// subset labeled low-confidence.
fn escalate(
    runner: &Runner,
    mut plan: RunnerPlan,
    reasons: Vec<Reason>,
    no_fallback: bool,
) -> RunnerPlan {
    if reasons.is_empty() {
        return plan;
    }
    if no_fallback {
        plan.reasons.extend(reasons);
        plan.reasons
            .sort_by(|a, b| (a.code, &a.message).cmp(&(b.code, &b.message)));
        plan.reasons
            .dedup_by(|a, b| a.code == b.code && a.message == b.message);
        if plan.mode == Mode::Subset && !plan.steps.is_empty() {
            plan.mode = Mode::LowConfidence;
        }
        return plan;
    }
    let mut full = full_plan(runner, reasons);
    full.indexed = plan.indexed;
    full.targets = plan.targets.map(|(_, total)| (total, total));
    full.tests = plan.tests;
    full.skipped = plan.skipped;
    full.cwd = plan.cwd;
    full
}

/// Which seeds a runner is responsible for.
fn in_scope(runner: &Runner, file: &str) -> bool {
    if !runner.contains(file) {
        return false;
    }
    match runner.kind {
        Kind::Command => true,
        Kind::Cargo | Kind::Nextest => {
            in_scope_language(runner, file)
                && runner.cargo.as_ref().is_some_and(|cargo| {
                    cargo
                        .owner(file)
                        .is_some_and(|package| cargo.scope.contains(&package.name))
                })
        }
        _ => in_scope_language(runner, file),
    }
}

/// Whether a change in `file` can change what the runner's base command
/// builds or runs: for Cargo, code in a package it tests or one they depend on.
fn affects(runner: &Runner, file: &str) -> bool {
    match (runner.kind, &runner.cargo) {
        (kind, Some(cargo)) if kind.is_cargo() => {
            file.ends_with(".rs")
                && cargo.owner(file).is_some_and(|package| {
                    cargo
                        .scope
                        .iter()
                        .any(|name| cargo.closure(name).contains(&package.name))
                })
        }
        _ => in_scope(runner, file),
    }
}

fn plan_runner(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    shared_schemas: &BTreeSet<String>,
    no_fallback: bool,
) -> RunnerPlan {
    if let Some(flag) = &runner.selects {
        let mut plan = full_plan(
            runner,
            vec![Reason::new(
                "command-selects",
                format!("the command already selects tests ({flag})"),
            )],
        );
        plan.mode = Mode::Command;
        return plan;
    }
    if let Some(label) = &runner.unknown {
        return full_plan(
            runner,
            vec![Reason::new(
                "unknown-runner",
                format!("{label} cannot be narrowed"),
            )],
        );
    }
    if let Some(error) = &runner.error {
        return full_plan(runner, vec![Reason::new("runner-facts", error.clone())]);
    }
    if analysis.files.is_empty() {
        let mut plan = full_plan(runner, Vec::new());
        plan.mode = Mode::Nothing;
        plan.steps.clear();
        return plan;
    }
    if runner.kind == Kind::BazelTest {
        return plan_bazel_runner(
            workspace,
            index,
            runner,
            analysis,
            shared_schemas,
            no_fallback,
        );
    }
    if runner.kind == Kind::Ctest {
        return plan_ctest_runner(
            workspace,
            index,
            runner,
            analysis,
            shared_schemas,
            no_fallback,
        );
    }
    // A change with no line range can reach tests anywhere, whatever their root.
    let mut reasons: Vec<Reason> = analysis.file_level.values().cloned().collect();
    let mut package_scope = BTreeMap::<String, Reason>::new();
    let mut triggered_files = BTreeSet::<&str>::new();
    let mark_dependents = |package_scope: &mut BTreeMap<String, Reason>,
                           cargo: &Cargo,
                           package: &str,
                           reason: Reason| {
        for dependent in cargo.dependents(&BTreeSet::from([package.to_owned()])) {
            package_scope
                .entry(dependent)
                .or_insert_with(|| reason.clone());
        }
    };
    // File-level triggers for files under this runner.
    for (file, _) in &analysis.files {
        let deleted = analysis.deleted.contains(file);
        if !runner.contains(file) && file.contains('/') {
            continue;
        }
        if let Some(reason) = file_trigger(workspace, index, runner, file) {
            triggered_files.insert(file.as_str());
            reasons.push(reason);
            continue;
        }
        let name = file_name(file);
        if runner.kind.is_cargo()
            && let Some(cargo) = &runner.cargo
            && let Some(package) = cargo.owner(file)
            && cargo.scope.contains(&package.name)
        {
            if name == "Cargo.toml" && file == &package.manifest {
                package_scope
                    .entry(package.name.clone())
                    .or_insert_with(|| {
                        Reason::new(
                            "package-config",
                            format!(
                                "{file} changed: {} and its dependents run in full",
                                package.name
                            ),
                        )
                    });
                continue;
            }
            if package
                .targets
                .iter()
                .any(|target| target.kind == "custom-build" && &target.src == file)
            {
                package_scope
                    .entry(package.name.clone())
                    .or_insert_with(|| {
                        Reason::new(
                            "package-config",
                            format!(
                                "{file} changed: build scripts can change {} and its dependents",
                                package.name
                            ),
                        )
                    });
                continue;
            }
            if package
                .targets
                .iter()
                .any(|target| target.kind == "proc-macro")
                && file.ends_with(".rs")
            {
                mark_dependents(
                    &mut package_scope,
                    cargo,
                    &package.name,
                    Reason::new(
                        "proc-macro",
                        format!("{} is a proc-macro crate", package.name),
                    ),
                );
                continue;
            }
        }
        if runner.kind == Kind::Pytest && name == "conftest.py" && runner.contains(file) {
            // Nested conftest: every test file under its directory.
            continue;
        }
        if language(index, file).is_some()
            && runner.contains(file)
            && in_scope_language(runner, file)
        {
            if let Some(error) = index.errors.get(file.as_str()) {
                reasons.push(Reason::new(
                    "parse-error",
                    format!(
                        "{file} has a parse error: {}",
                        justless_reports::summary::short(error, 120)
                    ),
                ));
                continue;
            }
            if !deleted && !index.files.contains_key(file.as_str()) {
                let why = index
                    .refresh
                    .skipped
                    .get(file.as_str())
                    .cloned()
                    .unwrap_or_else(|| "skipped by the index".into());
                reasons.push(Reason::new(
                    "unindexed",
                    format!("{file} is not indexed ({why})"),
                ));
                continue;
            }
            if deleted {
                // A deleted Rust file can leave a stale `mod` behind that only a
                // build of its package finds; elsewhere importers cannot be traced.
                if let Some(cargo) = &runner.cargo
                    && let Some(package) = cargo.owner(file)
                    && cargo.scope.contains(&package.name)
                {
                    mark_dependents(
                        &mut package_scope,
                        cargo,
                        &package.name,
                        Reason::new(
                            "deleted-file",
                            format!(
                                "{file} was deleted: {} and its dependents run in full",
                                package.name
                            ),
                        ),
                    );
                } else if !runner.kind.is_cargo() {
                    reasons.push(Reason::new(
                        "deleted-module",
                        format!("{file} was deleted; its importers cannot be traced"),
                    ));
                }
                continue;
            }
        }
        if let Some(reason) = analysis.unlinked.get(file)
            && runner.contains(file)
        {
            reasons.push(reason.clone());
        }
    }
    let mut whole_targets = BTreeMap::<(String, String), Reason>::new();
    for (file, line, macro_name) in &analysis.macros {
        if let Some(cargo) = &runner.cargo
            && let Some(package) = cargo.owner(file)
            && cargo.scope.contains(&package.name)
        {
            let reason = Reason::new(
                "macro",
                format!(
                    "{file}:{line} is inside macro_rules! {macro_name}; expansions are not indexed"
                ),
            );
            // A macro in an integration test file reaches only that test target.
            let tests_dir = join_rel(&package.dir, "tests");
            if under(file, &tests_dir)
                && let Some(target) = package.targets.iter().find(|target| {
                    target.kind == "test"
                        && (target.src == *file
                            || target
                                .src
                                .strip_suffix("/main.rs")
                                .is_some_and(|dir| under(file, dir)))
                })
            {
                whole_targets.insert((package.name.clone(), target.id()), reason);
                continue;
            }
            mark_dependents(&mut package_scope, cargo, &package.name, reason);
        }
    }

    // Binaries that integration tests run whole, as `CARGO_BIN_EXE_<bin>`.
    let mut covered_bins = BTreeSet::new();
    if let Some(cargo) = &runner.cargo {
        let mut texts = Texts::new(workspace);
        for package in cargo
            .packages
            .iter()
            .filter(|p| cargo.scope.contains(&p.name))
        {
            for target in package
                .targets
                .iter()
                .filter(|t| t.kind == "test" && t.test)
            {
                if let Some(text) = texts.get(&target.src) {
                    covered_bins.extend(black_box_bins(text));
                }
            }
        }
    }

    // Per-seed rules: every changed symbol must reach a test through an exact link.
    let definitions = &index.definitions;
    // Only tests the runner's plan keeps count: a test file pytest would not
    // collect satisfies nothing, so its change falls back instead.
    let runnable = |file: &str| in_scope(runner, file) && collects(workspace, index, runner, file);
    let user_args = cargo_user_args(&runner.base);
    // The same rules the runner's plan keeps a test by: a Cargo target the base
    // command runs (a test with no target runs with its package), a Go test,
    // example or fuzz target.
    let kept = |id: usize| {
        let definition = &definitions[id];
        runnable(&definition.location.file)
            && match (runner.kind, &runner.cargo) {
                (kind, Some(cargo)) if kind.is_cargo() => target_of(cargo, definition)
                    .is_none_or(|(package, target)| runs(package, target, &user_args).is_ok()),
                (Kind::Go, _) => go_test_like(definition),
                _ => true,
            }
    };
    // For `deno test`, trace static ES module `import` chains from each JS/TS
    // seed (and changed files) to Deno test files so namespace (`import * as`)
    // and duplicate-name calls still link cleanly without affecting other JS
    // runners' per-block semantics.
    let mut deno_seed_files = HashMap::<usize, BTreeMap<String, Hit>>::new();
    let mut extra_files = BTreeMap::<String, Hit>::new();
    if runner.kind == Kind::DenoTest
        && let Some(js_graph) = &analysis.js_graph
    {
        for (idx, seed) in analysis.seeds.iter().enumerate() {
            let starts = seed_matching_files(definitions, seed, is_js_file);
            if starts.is_empty() {
                continue;
            }
            let reached = js_graph.reach_deno_tests(index, &starts);
            if !reached.is_empty() {
                let map = deno_seed_files.entry(idx).or_default();
                for (test_file, (_line, why)) in reached {
                    map.entry(test_file.clone())
                        .or_insert_with(|| Hit::direct(why.clone()));
                    extra_files
                        .entry(test_file)
                        .or_insert_with(|| Hit::direct(why));
                }
            }
        }
        let changed_js: Vec<String> = analysis
            .files
            .iter()
            .filter(|(f, _)| is_js_file(f) && runner.contains(f) && !analysis.deleted.contains(f))
            .map(|(f, _)| f.clone())
            .collect();
        if !changed_js.is_empty() {
            record_direct_hits(
                &mut extra_files,
                js_graph
                    .reach_deno_tests(index, &changed_js)
                    .into_iter()
                    .map(|(f, (_, why))| (f, why)),
            );
        }
    }

    // For `pytest`, trace transitive `__init__.py` re-exports (bounded hops,
    // cycle-safe) so tests importing re-exported symbols via package namespaces
    // (`from pkg import changed_fn`, `from pkg import *`, `import pkg`) are
    // selected accurately while dynamic `__all__`, `importlib`, and ambiguous
    // star-imports conservatively fall back to the full suite.
    let mut py_seed_files = HashMap::<usize, BTreeMap<String, Hit>>::new();
    if runner.kind == Kind::Pytest {
        let changed_py: Vec<String> = analysis
            .files
            .iter()
            .filter(|(f, _)| {
                f.ends_with(".py") && runner.contains(f) && !analysis.deleted.contains(f)
            })
            .map(|(f, _)| f.clone())
            .collect();
        if !changed_py.is_empty() {
            let py_graph = PyReexportGraph::build(workspace, index, runner);
            for (idx, seed) in analysis.seeds.iter().enumerate() {
                let seed_def = &definitions[seed.id];
                if seed_def.test {
                    continue;
                }
                let mut exact_starts = Vec::<(String, Option<String>)>::new();
                let mut possible_starts = Vec::<(String, Option<String>)>::new();
                let push_def =
                    |id: usize, allow_file: bool, out: &mut Vec<(String, Option<String>)>| {
                        let def = &definitions[id];
                        if !def.location.file.ends_with(".py")
                            || !runner.contains(&def.location.file)
                            || def.test
                        {
                            return;
                        }
                        let sym = if matches!(def.kind.as_str(), "file" | "module") {
                            if !allow_file {
                                return;
                            }
                            None
                        } else {
                            name(def)
                                .split("::")
                                .next()
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        };
                        out.push((def.location.file.clone(), sym));
                    };
                push_def(seed.id, true, &mut exact_starts);
                for &dep in seed.dependents.keys() {
                    if seed.exact_dependents.contains(&dep) {
                        push_def(dep, false, &mut exact_starts);
                    } else {
                        push_def(dep, false, &mut possible_starts);
                    }
                }
                if !exact_starts.is_empty() {
                    let reach = py_graph.reach(index, &exact_starts);
                    reasons.extend(reach.reasons);
                    if !reach.test_files.is_empty() {
                        let map = py_seed_files.entry(idx).or_default();
                        for (test_file, why) in reach.test_files {
                            insert_better_hit(map, test_file.clone(), Hit::direct(why.clone()));
                            insert_better_hit(&mut extra_files, test_file, Hit::direct(why));
                        }
                    }
                }
                if !possible_starts.is_empty() {
                    let reach = py_graph.reach(index, &possible_starts);
                    reasons.extend(reach.reasons);
                    if !reach.test_files.is_empty() {
                        let map = py_seed_files.entry(idx).or_default();
                        for (test_file, why) in reach.test_files {
                            let hit = Hit {
                                hops: 1,
                                possible: true,
                                why: why.clone(),
                            };
                            insert_better_hit(map, test_file.clone(), hit);
                            insert_better_hit(
                                &mut extra_files,
                                test_file,
                                Hit {
                                    hops: 1,
                                    possible: true,
                                    why,
                                },
                            );
                        }
                    }
                }
            }
            // Also check file-level re-exports and package dynamic guards for
            // changed Python files (e.g. top-level constants, edited `__init__.py`,
            // or non-test `.py` files whose ancestor `__init__.py` uses `importlib`).
            let seeded_non_file: HashSet<&str> = analysis
                .seeds
                .iter()
                .map(|s| &definitions[s.id])
                .filter(|d| !matches!(d.kind.as_str(), "file" | "module"))
                .map(|d| d.location.file.as_str())
                .collect();
            let mut file_starts = Vec::<(String, Option<String>)>::new();
            for file in &changed_py {
                if runner.pytest_collects(file) {
                    continue;
                }
                if analysis.compile_files.contains(file)
                    || !seeded_non_file.contains(file.as_str())
                    || file_name(file) == "__init__.py"
                {
                    file_starts.push((file.clone(), None));
                }
            }
            if !file_starts.is_empty() {
                let reach = py_graph.reach(index, &file_starts);
                reasons.extend(reach.reasons);
                for (test_file, why) in reach.test_files {
                    insert_better_hit(&mut extra_files, test_file, Hit::direct(why));
                }
            }
            // Check ancestor package `__init__.py` dynamic guards for every
            // changed non-test Python file even when only a single function changed.
            let non_test_changed_py: Vec<String> = changed_py
                .iter()
                .filter(|f| !runner.pytest_collects(f))
                .cloned()
                .collect();
            reasons.extend(py_graph.ancestor_dynamic_reasons(&non_test_changed_py));
        }
    }

    // Directly changed Mocha test files (even outside a `describe`/`it` block)
    // must still select themselves rather than collapsing to `Mode::Nothing`.
    if runner.kind == Kind::Mocha {
        for (file, _) in &analysis.files {
            if !analysis.deleted.contains(file) && mocha_collects(index, runner, file) {
                insert_better_hit(
                    &mut extra_files,
                    file.clone(),
                    Hit {
                        hops: 0,
                        possible: false,
                        why: "changed test".into(),
                    },
                );
            }
        }
    }

    // For Ruby Minitest / Rails test, propagate from changed/reached `.rb` files
    // via `RubyGraph` (`require_relative`/`require`), Rails autoloaded class/module
    // constant references, controller route helpers, and Rails/Ruby path conventions.
    let mut minitest_seed_files = HashMap::<usize, BTreeMap<String, Hit>>::new();
    if runner.kind == Kind::Minitest {
        let changed_rb: Vec<String> = analysis
            .files
            .iter()
            .filter(|(f, _)| {
                f.ends_with(".rb") && runner.contains(f) && !analysis.deleted.contains(f)
            })
            .map(|(f, _)| f.clone())
            .collect();
        if !changed_rb.is_empty() {
            let mt_graph =
                MinitestGraph::build(workspace, index, runner, analysis.ruby_graph.as_ref());
            for (idx, seed) in analysis.seeds.iter().enumerate() {
                let seed_def = &definitions[seed.id];
                let seed_file = &seed_def.location.file;
                if !seed_file.ends_with(".rb") || !runner.contains(seed_file) {
                    continue;
                }
                if is_minitest_file(&runner.root, seed_file) {
                    let hit = Hit {
                        hops: 0,
                        possible: false,
                        why: "changed test".into(),
                    };
                    insert_better_hit(
                        minitest_seed_files.entry(idx).or_default(),
                        seed_file.clone(),
                        Hit {
                            hops: 0,
                            possible: false,
                            why: "changed test".into(),
                        },
                    );
                    insert_better_hit(&mut extra_files, seed_file.clone(), hit);
                    continue;
                }
                let map = minitest_seed_files.entry(idx).or_default();
                let mut starts = vec![seed_file.clone()];
                let mut seen_starts = HashSet::from([seed_file.as_str()]);
                for (&dep, &hops) in &seed.dependents {
                    let dep_def = &definitions[dep];
                    let dep_file = &dep_def.location.file;
                    if !dep_file.ends_with(".rb") || !runner.contains(dep_file) {
                        continue;
                    }
                    if is_minitest_file(&runner.root, dep_file) {
                        let possible = !seed.exact_dependents.contains(&dep);
                        let why =
                            format!("{} in {dep_file} reaches {}", name(dep_def), name(seed_def));
                        insert_better_hit(
                            map,
                            dep_file.clone(),
                            Hit {
                                hops,
                                possible,
                                why: why.clone(),
                            },
                        );
                        insert_better_hit(
                            &mut extra_files,
                            dep_file.clone(),
                            Hit {
                                hops,
                                possible,
                                why,
                            },
                        );
                    } else if seen_starts.insert(dep_file.as_str()) {
                        starts.push(dep_file.clone());
                    }
                }
                for (test_file, why) in mt_graph.reach(index, runner, &starts) {
                    insert_better_hit(map, test_file.clone(), Hit::direct(why.clone()));
                    insert_better_hit(&mut extra_files, test_file, Hit::direct(why));
                }
            }
            // Directly changed Minitest files (even outside any method/class).
            for file in &changed_rb {
                if is_minitest_file(&runner.root, file) {
                    insert_better_hit(
                        &mut extra_files,
                        file.clone(),
                        Hit {
                            hops: 0,
                            possible: false,
                            why: "changed test".into(),
                        },
                    );
                }
            }
            // Non-test `.rb` files edited outside any symbol seed (e.g. top-level DSL).
            let seeded_rb: HashSet<&str> = analysis
                .seeds
                .iter()
                .map(|s| definitions[s.id].location.file.as_str())
                .filter(|f| f.ends_with(".rb"))
                .collect();
            let unseeded_rb: Vec<String> = changed_rb
                .iter()
                .filter(|f| !is_minitest_file(&runner.root, f) && !seeded_rb.contains(f.as_str()))
                .cloned()
                .collect();
            if !unseeded_rb.is_empty() {
                for (test_file, why) in mt_graph.reach(index, runner, &unseeded_rb) {
                    insert_better_hit(&mut extra_files, test_file, Hit::direct(why));
                }
            }
        }
    }

    for (seed_idx, seed) in analysis.seeds.iter().enumerate() {
        let definition = &definitions[seed.id];
        if !seed.rules
            || definition.test
            || triggered_files.contains(definition.location.file.as_str())
        {
            continue;
        }
        // When a single concrete definition spans the entire file (same line
        // range as its `"file"` wrapper node), `changed_in` seeds both; let the
        // concrete definition's rules decide instead of flagging the empty file
        // wrapper with `no-tests`.
        if definition.kind == "file"
            && !matches!(
                index.grammar(&definition.location.file),
                Some(Grammar::Vue | Grammar::Svelte | Grammar::Astro)
            )
            && analysis.seeds.iter().any(|other| {
                other.id != seed.id
                    && other.rules
                    && definitions[other.id].kind != "file"
                    && definitions[other.id].location == definition.location
            })
        {
            continue;
        }
        let tests: Vec<&Hit> = seed
            .tests
            .iter()
            .filter(|(id, _)| kept(**id))
            .map(|(_, hit)| hit)
            .chain(
                seed.files
                    .iter()
                    .filter(|(file, _)| runnable(file))
                    .map(|(_, hit)| hit),
            )
            .chain(
                deno_seed_files
                    .get(&seed_idx)
                    .into_iter()
                    .flat_map(|map| map.iter())
                    .filter(|(file, _)| runnable(file))
                    .map(|(_, hit)| hit),
            )
            .chain(
                py_seed_files
                    .get(&seed_idx)
                    .into_iter()
                    .flat_map(|map| map.iter())
                    .filter(|(file, _)| runnable(file))
                    .map(|(_, hit)| hit),
            )
            .chain(
                minitest_seed_files
                    .get(&seed_idx)
                    .into_iter()
                    .flat_map(|map| map.iter())
                    .filter(|(file, _)| runnable(file))
                    .map(|(_, hit)| hit),
            )
            .collect();
        // A change concerns this runner when its base command builds or runs the
        // code, or when, in the runner's language, it reaches the runner's tests
        // from elsewhere, such as a shared module above a runner started in a
        // subdirectory.
        let file = &definition.location.file;
        let concerned =
            affects(runner, file) || (in_scope_language(runner, file) && !tests.is_empty());
        if !concerned {
            continue;
        }
        // Code in a binary that an integration test runs whole is exercised by
        // it. Example code no test calls only has to compile, which the plan
        // builds; benchmarks `cargo test` does not build at all.
        if let Some(cargo) = &runner.cargo
            && let Some((_, target)) = target_of(cargo, definition)
            && ((target.kind == "bin" && covered_bins.contains(&target.name))
                || target.kind == "example"
                || (target.kind == "bench" && !target.test))
        {
            continue;
        }
        if let Some(capped) = &seed.capped {
            reasons.push(Reason::new(
                "walk-capped",
                format!(
                    "the impact walk from {capped} stopped at its cap; the subset could be incomplete"
                ),
            ));
            continue;
        }
        if let Some(reason) = &seed.module_fallback {
            reasons.push(reason.clone());
            continue;
        }
        let mut member_failed = false;
        for check in &seed.module_checks {
            let member = &definitions[check.id];
            if let Some(cargo) = &runner.cargo
                && let Some((_, target)) = target_of(cargo, member)
                && ((target.kind == "bin" && covered_bins.contains(&target.name))
                    || target.kind == "example"
                    || (target.kind == "bench" && !target.test))
            {
                continue;
            }
            let has_certain = check
                .tests
                .iter()
                .any(|(&tid, &possible)| !possible && kept(tid))
                || check
                    .files
                    .iter()
                    .any(|(file, &possible)| !possible && runnable(file));
            if has_certain {
                continue;
            }
            let has_any = check.tests.keys().any(|&tid| kept(tid))
                || check.files.keys().any(|file| runnable(file));
            let member_label = format!("{} ({})", name(member), member.location);
            if has_any {
                reasons.push(Reason::new(
                    "inferred-only",
                    format!(
                        "{member_label} reaches tests only through inferred links or name matches"
                    ),
                ));
            } else {
                reasons.push(Reason::new(
                    "no-tests",
                    format!("no test reaches {member_label} through indexed links"),
                ));
            }
            member_failed = true;
        }
        if member_failed {
            continue;
        }
        let label = format!("{} ({})", name(definition), definition.location);
        if tests.iter().any(|hit| !hit.possible) {
            continue;
        }
        if !tests.is_empty() {
            reasons.push(Reason::new(
                "inferred-only",
                format!("{label} reaches tests only through inferred links or name matches"),
            ));
        } else if seed.new
            && !is_file_based_route_handler(definition)
            && ((seed.unused && seed.dependents.is_empty())
                || (!seed.dependents.is_empty()
                    && seed.dependents.keys().all(|&dependent| {
                        runner
                            .cargo
                            .as_ref()
                            .and_then(|cargo| target_of(cargo, &definitions[dependent]))
                            .is_some_and(|(_, target)| target.kind == "example")
                    })))
        {
            // Nothing can call a definition that did not exist and has no
            // users, or only examples, which the plan builds.
        } else {
            reasons.push(Reason::new(
                "no-tests",
                format!("no test reaches {label} through indexed links"),
            ));
        }
    }

    // Sound cross-layer schema-to-test guards: ONLY allow a test subset for a
    // modified OpenAPI, AsyncAPI, Protobuf, GraphQL, Prisma, or SQL schema file
    // when it is not a migration/codegen trigger, has no `build.rs`/codegen or
    // dynamic runtime file read, every changed hunk maps cleanly to concrete
    // indexed schema symbol(s), and every touched schema symbol has explicit
    // non-empty graph links to downstream code AND runnable tests in scope.
    if !analysis.schema_files.is_empty() {
        let mut schema_texts = Texts::new(workspace);
        for file in &analysis.schema_files {
            if triggered_files.contains(file.as_str()) {
                continue;
            }
            if is_schema_migration_file(file) {
                reasons.push(Reason::new(
                    "schema-migration",
                    format!("{file} is a schema migration file; running the full suite"),
                ));
                continue;
            }
            if let Some(cfg) = repo_schema_codegen_config(workspace, index, runner, file) {
                reasons.push(Reason::new(
                    "schema-codegen",
                    format!(
                        "{file} changed with schema codegen ({cfg}); impact cannot be bounded statically"
                    ),
                ));
                continue;
            }
            if let Some((reader, line)) =
                schema_runtime_read(index, &mut schema_texts, runner, file)
            {
                reasons.push(Reason::new(
                    "schema-runtime-load",
                    format!(
                        "{file} is read dynamically at runtime at {reader}:{line}; running the full suite"
                    ),
                ));
                continue;
            }
            let reaches_runner = analysis.seeds.iter().enumerate().any(|(idx, seed)| {
                definitions[seed.id].location.file == *file
                    && (seed.tests.keys().any(|&tid| kept(tid))
                        || seed.files.keys().any(|f| runnable(f))
                        || deno_seed_files
                            .get(&idx)
                            .is_some_and(|m| m.keys().any(|f| runnable(f)))
                        || py_seed_files
                            .get(&idx)
                            .is_some_and(|m| m.keys().any(|f| runnable(f)))
                        || minitest_seed_files
                            .get(&idx)
                            .is_some_and(|m| m.keys().any(|f| runnable(f))))
            });
            let applies = runner.contains(file) || shared_schemas.contains(file) || reaches_runner;
            if !applies {
                continue;
            }
            if analysis.deleted.contains(file) {
                reasons.push(Reason::new(
                    "schema-unbounded",
                    format!(
                        "{file} was deleted; schema file changed with no statically bounded test subset"
                    ),
                ));
                continue;
            }
            if let Some(removed) = analysis.schema_removed_symbols.get(file) {
                reasons.push(Reason::new(
                    "schema-unbounded",
                    format!(
                        "schema symbol {} removed from {file}; schema file changed with no statically bounded test subset",
                        removed.join(", ")
                    ),
                ));
                continue;
            }
            if let Some(detail) = analysis.schema_unindexed_hunks.get(file) {
                reasons.push(Reason::new(
                    "schema-unbounded",
                    format!("{detail}; schema file changed with no statically bounded test subset"),
                ));
                continue;
            }
            let Some(hunk_seeds) = analysis
                .schema_hunk_seeds
                .get(file)
                .filter(|set| !set.is_empty())
            else {
                reasons.push(Reason::new(
                    "schema-unbounded",
                    format!("{file}: schema file changed with no statically bounded test subset"),
                ));
                continue;
            };
            for &seed_id in hunk_seeds {
                let Some(&seed_idx) = analysis.seed_ids.get(&seed_id) else {
                    reasons.push(Reason::new(
                        "schema-unbounded",
                        format!(
                            "{file}: schema file changed with no statically bounded test subset"
                        ),
                    ));
                    continue;
                };
                let seed = &analysis.seeds[seed_idx];
                if let Some(capped) = &seed.capped {
                    reasons.push(Reason::new(
                        "walk-capped",
                        format!(
                            "the impact walk from {capped} stopped at its cap; the subset could be incomplete"
                        ),
                    ));
                    continue;
                }
                let has_runnable_test = seed.tests.keys().any(|&tid| kept(tid))
                    || seed.files.keys().any(|f| runnable(f))
                    || deno_seed_files
                        .get(&seed_idx)
                        .is_some_and(|m| m.keys().any(|f| runnable(f)))
                    || py_seed_files
                        .get(&seed_idx)
                        .is_some_and(|m| m.keys().any(|f| runnable(f)))
                    || minitest_seed_files
                        .get(&seed_idx)
                        .is_some_and(|m| m.keys().any(|f| runnable(f)));
                let has_downstream_code = seed.dependents.keys().any(|&dep| {
                    let dep_file = &definitions[dep].location.file;
                    !is_schema_file(index, dep_file)
                        && (affects(runner, dep_file)
                            || (runner.contains(dep_file) && in_scope_language(runner, dep_file)))
                }) || seed.tests.keys().any(|&tid| {
                    let test_file = &definitions[tid].location.file;
                    !is_schema_file(index, test_file) && kept(tid)
                });
                if !has_runnable_test || !has_downstream_code {
                    reasons.push(Reason::new(
                        "schema-unbounded",
                        format!(
                            "{file}: schema file changed with no statically bounded test subset (symbol {} has no linked tests in {} scope)",
                            name(&definitions[seed_id]),
                            runner.kind.label()
                        ),
                    ));
                }
            }
        }
    }

    // Conservative JS/TS barrel re-export and computed dynamic import guards:
    // widen to the full suite whenever a touched barrel has alias/unresolved
    // importers or a computed `import(expr)`/`require(expr)` may load a changed file.
    if runner.kind.is_js()
        && let Some(js_graph) = &analysis.js_graph
    {
        let mut js_seen = HashSet::<&str>::new();
        let mut js_touched = Vec::<String>::new();
        let changed_js = analysis
            .files
            .iter()
            .filter(|(f, _)| is_js_file(f) && runner.contains(f) && !analysis.deleted.contains(f))
            .map(|(f, _)| f.as_str());
        let dep_js = analysis.seeds.iter().flat_map(|seed| {
            seed.dependents
                .keys()
                .map(|&dep| definitions[dep].location.file.as_str())
                .filter(|f| is_js_file(f) && runner.contains(f))
        });
        for f in changed_js.chain(dep_js) {
            if js_seen.insert(f) {
                js_touched.push(f.to_owned());
            }
        }
        if !js_touched.is_empty() {
            let reach = js_graph.reach_from(index, &js_touched);
            for (barrel, importer, line, spec) in reach.alias_barrels {
                if runner.contains(&barrel) {
                    reasons.push(Reason::new(
                        "barrel-reexport",
                        format!(
                            "barrel {barrel} is imported via path alias '{spec}' at {importer}:{line}"
                        ),
                    ));
                }
            }
            for (barrel, line, spec) in reach.unresolved_barrels {
                if runner.contains(&barrel) {
                    reasons.push(Reason::new(
                        "barrel-reexport",
                        format!("barrel {barrel}:{line} has unresolved re-export '{spec}'"),
                    ));
                }
            }
            for (importer, line, kind, target) in reach.computed_hits {
                if runner.contains(&importer) && runner.contains(&target) {
                    reasons.push(Reason::new(
                        "dynamic-import",
                        format!("computed {kind} at {importer}:{line} may load {target}"),
                    ));
                }
            }
            for (file, _) in &analysis.files {
                if runner.contains(file)
                    && js_graph.barrels.contains(file)
                    && !reach.test_files.keys().any(|test| runnable(test))
                {
                    reasons.push(Reason::new(
                        "barrel-reexport",
                        format!(
                            "{file} is a barrel re-export with no statically traceable test importers"
                        ),
                    ));
                }
            }
        }
    }

    // Conservative Ruby dynamic-loader & Dart reflection guards: widen to full
    // suite when non-test code changes alongside a dynamic loader / `dart:mirrors`.
    if matches!(runner.kind, Kind::Rspec | Kind::Minitest)
        && let Some(ruby_graph) = &analysis.ruby_graph
        && analysis.files.iter().any(|(file, _)| {
            file.ends_with(".rb")
                && runner.contains(file)
                && match runner.kind {
                    Kind::Rspec => !file.ends_with("_spec.rb"),
                    Kind::Minitest => !is_minitest_file(&runner.root, file),
                    _ => true,
                }
        })
        && let Some((loader, line, kind)) = ruby_graph
            .dynamic_loaders
            .iter()
            .find(|(loader, _, _)| runner.contains(loader))
    {
        reasons.push(Reason::new(
            "dynamic-import",
            format!("{kind} at {loader}:{line} loads Ruby files dynamically"),
        ));
    }
    if runner.kind == Kind::DartTest
        && let Some(dart_graph) = &analysis.dart_graph
        && analysis.files.iter().any(|(file, _)| {
            file.ends_with(".dart") && runner.contains(file) && !is_dart_test_path(file)
        })
        && let Some((site, line)) = dart_graph
            .reflection_sites
            .iter()
            .find(|(site, _)| runner.contains(site))
    {
        reasons.push(Reason::new(
            "dynamic-import",
            format!("dart:mirrors at {site}:{line} uses runtime reflection"),
        ));
    }

    // A configuration the base command reads but Justless could not may select
    // any tests, so the change falls back as a custom configuration does.
    if let Some(why) = &runner.unreadable {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    // Conservative discovery guards: never select a test file that custom runner
    // configuration (`dart_test.yaml`, `deno.json`/`deno.jsonc`, or `.mocharc.*`)
    // would exclude or miss custom-matched test paths.
    if runner.kind == Kind::Mocha
        && let Some(why) = &runner.discovery.custom
    {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    if runner.kind == Kind::DartTest
        && let Some(why) = dart_custom_test_config(workspace, runner)
    {
        reasons.push(Reason::new("test-config", why));
    }
    if runner.kind == Kind::DenoTest
        && let Some(why) = deno_custom_test_config(workspace, index, runner)
    {
        reasons.push(Reason::new("test-config", why));
    }
    // Zig soundness guards: `zig build test` has no universal filter flag;
    // `zig test <file.zig>` only subsets when changes stay within `<file.zig>`,
    // the Zig grammar indexed every test block, and no `refAllDecls`/`@import`
    // indirection can pull in untraced tests.
    if runner.kind == Kind::ZigTest {
        zig_soundness_checks(
            workspace,
            index,
            runner,
            analysis,
            &triggered_files,
            &mut reasons,
        );
    }
    // C#, Java, Kotlin, PHP, Elixir and Swift runners: projects that each run
    // their own tests, test discovery configured past what Justless reads,
    // and code a framework loads without naming it.
    let polyglot_change = runner.kind.is_polyglot()
        && analysis
            .files
            .iter()
            .any(|(file, _)| runner.contains(file) && in_scope_language(runner, file));
    if polyglot_change {
        if let Some(why) = &runner.discovery.modules {
            reasons.push(Reason::new("multi-module", why.clone()));
        }
        if let Some(why) = &runner.discovery.custom {
            reasons.push(Reason::new("test-config", why.clone()));
        }
        if let Some(graph) = &analysis.type_graph
            && let Some((site, line, marker)) = graph.dynamic.iter().find(|(site, _, _)| {
                runner.contains(site)
                    && in_scope_language(runner, site)
                    && analysis.type_reach.contains(site)
            })
        {
            reasons.push(Reason::new(
                "dynamic-import",
                format!(
                    "{marker} at {site}:{line}: its framework loads the class without naming it"
                ),
            ));
        }
        if runner.kind == Kind::Sbt
            && let Some(graph) = &analysis.scala_graph
            && let Some((site, line, marker)) = graph.dynamic.iter().find(|(site, _, _)| {
                runner.contains(site)
                    && in_scope_language(runner, site)
                    && analysis.scala_reach.contains(site)
            })
        {
            reasons.push(Reason::new(
                "dynamic-import",
                format!(
                    "{marker} at {site}:{line}: reflection or framework loading cannot be traced statically"
                ),
            ));
        }
    }

    let mut plan = match runner.kind {
        Kind::Cargo | Kind::Nextest => cargo_plan(
            workspace,
            index,
            runner,
            analysis,
            &package_scope,
            &whole_targets,
        ),
        Kind::Pytest => file_plan(workspace, index, runner, analysis, true, &extra_files),
        Kind::Jest
        | Kind::Vitest
        | Kind::Bun
        | Kind::NodeTest
        | Kind::Playwright
        | Kind::Mocha
        | Kind::DenoTest
        | Kind::DartTest
        | Kind::Rspec
        | Kind::Minitest => file_plan(workspace, index, runner, analysis, false, &extra_files),
        Kind::Go => go_plan(workspace, index, runner, analysis),
        Kind::ZigTest => match zig_plan(workspace, index, runner, analysis) {
            Ok(plan) => plan,
            Err(reason) => {
                reasons.push(reason);
                full_plan(runner, Vec::new())
            }
        },
        Kind::Phpunit | Kind::Mix => {
            file_plan(workspace, index, runner, analysis, false, &extra_files)
        }
        Kind::Dotnet | Kind::Maven | Kind::Gradle | Kind::Sbt | Kind::Swift => {
            match class_plan(workspace, index, runner, analysis) {
                Ok(plan) => plan,
                Err(reason) => {
                    reasons.push(reason);
                    full_plan(runner, Vec::new())
                }
            }
        }
        Kind::BazelTest | Kind::Ctest => full_plan(runner, Vec::new()),
        Kind::Command => full_plan(runner, Vec::new()),
    };
    // Preserve runner-limit/glob-path fallback reasons from `file_plan` if
    // other fallback reasons also apply.
    if plan.mode == Mode::Full && !plan.reasons.is_empty() && !reasons.is_empty() {
        reasons.append(&mut plan.reasons);
    }
    // Package scope is a subset reason, not a fallback; say why it widened.
    let mut package_reasons: Vec<Reason> = package_scope.into_values().collect();
    package_reasons.sort_by(|a, b| a.message.cmp(&b.message));
    package_reasons.dedup_by(|a, b| a.message == b.message);
    plan.reasons.extend(package_reasons);
    if plan.indexed > 0 && plan.mode == Mode::Subset {
        let share = plan.selected * 100 / plan.indexed;
        if share >= TOO_BROAD_PERCENT {
            reasons.push(Reason::new(
                "too-broad",
                format!(
                    "the subset reaches {share}% of indexed {}",
                    plural_noun(runner.kind.unit())
                ),
            ));
        }
    }
    reasons.sort_by(|a, b| (a.code, &a.message).cmp(&(b.code, &b.message)));
    reasons.dedup_by(|a, b| a.code == b.code && a.message == b.message);
    escalate(runner, plan, reasons, no_fallback)
}

fn in_scope_language(runner: &Runner, file: &str) -> bool {
    match runner.kind {
        Kind::Cargo | Kind::Nextest => file.ends_with(".rs"),
        Kind::Pytest => file.ends_with(".py"),
        Kind::Jest
        | Kind::Vitest
        | Kind::Bun
        | Kind::NodeTest
        | Kind::Playwright
        | Kind::Mocha
        | Kind::DenoTest => is_js_file(file),
        Kind::DartTest => file.ends_with(".dart"),
        Kind::Rspec | Kind::Minitest => file.ends_with(".rb"),
        Kind::Go => file.ends_with(".go"),
        Kind::ZigTest => file.ends_with(".zig"),
        Kind::Dotnet => Family::of(file) == Some(Family::Dotnet),
        Kind::Maven | Kind::Gradle => Family::of(file) == Some(Family::Jvm),
        Kind::Sbt => file.ends_with(".scala") || file.ends_with(".java"),
        Kind::Phpunit => Family::of(file) == Some(Family::Php),
        Kind::Mix => Family::of(file) == Some(Family::Elixir),
        Kind::Swift => Family::of(file) == Some(Family::Swift),
        Kind::Ctest => is_c_cpp_file(file),
        Kind::BazelTest | Kind::Command => false,
    }
}

/// Checks if `<runner.root>/dart_test.yaml` defines custom test paths, filename
/// globs, or tag inclusion/exclusion rules that change what `dart test` runs,
/// and returns the reason to run the whole suite.
fn dart_custom_test_config(workspace: &Workspace, runner: &Runner) -> Option<String> {
    let rel = join_rel(&runner.root, "dart_test.yaml");
    let text = match crate::runners::read_config(workspace, &rel) {
        Ok(text) => text?,
        Err(why) => return Some(why),
    };
    let custom = text.lines().any(|raw| {
        if raw.starts_with([' ', '\t', '#']) {
            return false;
        }
        let line = raw.split('#').next().unwrap_or(raw).trim();
        line.starts_with("paths:")
            || line.starts_with("filename:")
            || line.starts_with("include_tags:")
            || line.starts_with("exclude_tags:")
    });
    custom.then(|| format!("{rel} configures custom Dart test discovery or tag filters"))
}

/// Checks if `<runner.root>/deno.json` or `deno.jsonc` configures custom test
/// `include`/`exclude` rules (or a top-level `exclude` matching indexed Deno
/// test files) that change what `deno test` discovers, and returns the reason to
/// run the whole suite.
fn deno_custom_test_config(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
) -> Option<String> {
    for name in ["deno.json", "deno.jsonc"] {
        let rel = join_rel(&runner.root, name);
        let text = match crate::runners::read_config(workspace, &rel) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(why) => return Some(why),
        };
        let cleaned = strip_jsonc(&text);
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&cleaned) else {
            continue;
        };
        if json
            .get("test")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|test| test.contains_key("include") || test.contains_key("exclude"))
        {
            return Some(format!(
                "{rel} configures custom Deno test include/exclude rules"
            ));
        }
        if let Some(excludes) = json.get("exclude").and_then(serde_json::Value::as_array) {
            let matches_test = excludes.iter().filter_map(|v| v.as_str()).any(|entry| {
                let clean = entry.trim_start_matches("./").trim_end_matches('/');
                if clean.is_empty() {
                    return false;
                }
                if clean.contains('*') && clean.contains("test") {
                    return true;
                }
                let prefix = format!("{clean}/");
                index.files.keys().any(|file| {
                    runner.contains(file) && is_deno_test_file(file) && {
                        let local = runner.relative(file);
                        local == clean || local.starts_with(&prefix)
                    }
                })
            });
            if matches_test {
                return Some(format!(
                    "{rel} configures custom Deno test include/exclude rules"
                ));
            }
        }
    }
    None
}

/// Everything selected for one runner, with the strongest evidence per unit.
fn gather<'a>(
    index: &Index,
    runner: &Runner,
    analysis: &'a Analysis,
) -> (BTreeMap<usize, &'a Hit>, BTreeMap<String, &'a Hit>) {
    let definitions = &index.definitions;
    let mut tests = BTreeMap::<usize, &Hit>::new();
    let mut files = BTreeMap::<String, &Hit>::new();
    for seed in &analysis.seeds {
        for (&id, hit) in &seed.tests {
            if in_scope(runner, &definitions[id].location.file) {
                insert_better_hit_ref(&mut tests, id, hit);
            }
        }
        for (file, hit) in &seed.files {
            if in_scope(runner, file) {
                insert_better_hit_ref(&mut files, file.clone(), hit);
            }
        }
    }
    for (&id, hit) in &analysis.mentioned_tests {
        if in_scope(runner, &definitions[id].location.file) {
            tests.entry(id).or_insert(hit);
        }
    }
    for (file, hit) in &analysis.mentioned_files {
        if in_scope(runner, file) {
            files.entry(file.clone()).or_insert(hit);
        }
    }
    (tests, files)
}

fn confidence(hit: &Hit) -> &'static str {
    if hit.why.starts_with("mentions ") {
        "mention"
    } else if hit.why == "changed test" {
        "changed-test"
    } else if hit.possible {
        "possible"
    } else {
        "exact"
    }
}

/// Appends Justless's own flags before any `--` in the base command and test
/// arguments after it. The base command's own options, such as fail-fast
/// behavior, are kept as they are.
pub fn cargo_argv(base: &[String], flags: &[String], test_args: &[String]) -> Vec<String> {
    let split = base.iter().position(|word| word == "--");
    let (head, tail) = match split {
        Some(at) => (&base[..at], &base[at + 1..]),
        None => (base, &base[base.len()..]),
    };
    let mut argv = head.to_vec();
    argv.extend(flags.iter().cloned());
    if !tail.is_empty() || !test_args.is_empty() {
        argv.push("--".into());
        argv.extend(tail.iter().cloned());
        argv.extend(test_args.iter().cloned());
    }
    argv
}

fn argv_bytes(argv: &[String]) -> usize {
    argv.iter().map(|word| word.len() + 1).sum()
}

/// The target of a Rust definition, by the first segment of its qualified name.
fn target_of<'c>(cargo: &'c Cargo, definition: &Definition) -> Option<(&'c Package, &'c Target)> {
    let prefix = definition.qualified.split("::").next()?;
    cargo.target(prefix)
}

/// Whether a target runs under the base command: tests enabled and required
/// features on.
fn runs(package: &Package, target: &Target, args: &[String]) -> Result<(), String> {
    if !target.test {
        return Err(format!(
            "skipped like cargo test: {} sets test = false",
            target.src
        ));
    }
    features_on(package, target, args)
}

/// Whether plain `cargo test` compiles a target: one it runs, or any example.
fn builds(package: &Package, target: &Target, args: &[String]) -> bool {
    if target.kind == "example" {
        features_on(package, target, args).is_ok()
    } else {
        runs(package, target, args).is_ok()
    }
}

/// Whether the target's required features are on under the base command.
fn features_on(package: &Package, target: &Target, args: &[String]) -> Result<(), String> {
    if !target.required.is_empty()
        && let Some(enabled) = enabled_features(package, args)
    {
        let missing: Vec<&str> = target
            .required
            .iter()
            .filter(|feature| !enabled.contains(*feature))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "skipped like cargo test: {} requires feature {}",
                target.src,
                missing.join(", ")
            ));
        }
    }
    Ok(())
}

/// Test attributes, counted to find tests the index cannot see.
fn test_attributes(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("#[")
                && (line.starts_with("#[test]")
                    || line.contains("::test]")
                    || line.contains("::test(")
                    || line.starts_with("#[rstest")
                    || line.starts_with("#[test_case"))
        })
        .count()
}

fn cargo_plan(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    package_scope: &BTreeMap<String, Reason>,
    whole_targets: &BTreeMap<(String, String), Reason>,
) -> RunnerPlan {
    let cargo = runner.cargo.as_ref().expect("cargo facts");
    let definitions = &index.definitions;
    let user_args = cargo_user_args(&runner.base);
    let mut plan = full_plan(runner, Vec::new());
    plan.mode = Mode::Subset;
    plan.steps.clear();
    let mut texts = Texts::new(workspace);

    // Indexed tests in runnable targets of the packages in scope, plus per-file
    // test definition counts so opaque-target checks stay O(1).
    let mut indexed = 0;
    let mut test_targets = BTreeSet::new();
    let mut test_counts = HashMap::<&str, usize>::new();
    for definition in definitions.iter().filter(|d| d.test) {
        *test_counts
            .entry(definition.location.file.as_str())
            .or_default() += 1;
        if let Some((package, target)) = target_of(cargo, definition)
            && cargo.scope.contains(&package.name)
            && runs(package, target, &user_args).is_ok()
        {
            indexed += 1;
            test_targets.insert((
                package.name.clone(),
                target.name.clone(),
                target.kind.clone(),
            ));
        }
    }
    let (tests, files) = gather(index, runner, analysis);

    // Packages whose library or binary code changed, directly or through a
    // reached definition. Test, example and bench code reaches nothing else.
    let mut touched = BTreeSet::new();
    let mut build = BTreeSet::<(String, String)>::new();
    let shared = |target: &Target| !matches!(target.kind.as_str(), "test" | "example" | "bench");
    let mut mark_target = |package: &Package, target: &Target, touch: bool, do_build: bool| {
        if touch && shared(target) {
            touched.insert(package.name.clone());
        }
        if do_build
            && cargo.scope.contains(&package.name)
            && target.build_flag().is_some()
            && builds(package, target, &user_args)
        {
            build.insert((package.name.clone(), target.id()));
        }
    };
    for seed in &analysis.seeds {
        let definition = &definitions[seed.id];
        let seed_affects = affects(runner, &definition.location.file);
        let seed_is_schema = is_schema_file(index, &definition.location.file);
        if !seed_affects && !seed_is_schema {
            continue;
        }
        let touches_prod = !definition.test && !seed.cfg_test_container;
        if seed_affects && let Some((package, target)) = target_of(cargo, definition) {
            mark_target(package, target, touches_prod, true);
        }
        for (&dependent, &distance) in &seed.dependents {
            let dependent = &definitions[dependent];
            if affects(runner, &dependent.location.file)
                && let Some((package, target)) = target_of(cargo, dependent)
            {
                mark_target(package, target, touches_prod, seed_affects && distance == 1);
            }
        }
    }
    for file in &analysis.compile_files {
        if !affects(runner, file) {
            continue;
        }
        let mut found = false;
        for definition in definitions.iter().filter(|d| &d.location.file == file) {
            if let Some((package, target)) = target_of(cargo, definition) {
                mark_target(package, target, true, true);
                found = true;
            }
        }
        if !found && let Some(package) = cargo.owner(file) {
            for target in &package.targets {
                if &target.src == file || (target.is_lib() && !found) {
                    mark_target(package, target, true, true);
                    found = true;
                }
            }
        }
    }
    let touched_or_dependents = cargo.dependents(&touched);

    // Whole packages first; nothing else runs in them.
    let packages: BTreeSet<String> = cargo
        .dependents(&package_scope.keys().cloned().collect())
        .into_iter()
        .filter(|name| cargo.scope.contains(name))
        .collect();

    let mut selected = Vec::<Selected>::new();
    let mut unfiltered = BTreeSet::<(String, String)>::new();
    let mut named = BTreeMap::<(String, String), Vec<String>>::new();
    let mut plain = true;
    for (&id, hit) in &tests {
        let definition = &definitions[id];
        let Some((package, target)) = target_of(cargo, definition) else {
            if let Some(package) = cargo.owner(&definition.location.file) {
                plan.reasons.push(Reason::new(
                    "unmapped-test",
                    format!(
                        "{} at {} has no Cargo target; {} runs in full",
                        name(definition),
                        definition.location,
                        package.name
                    ),
                ));
                if cargo.scope.contains(&package.name) {
                    unfiltered.extend(package_targets(cargo, &package.name, &user_args));
                }
            }
            continue;
        };
        if !cargo.scope.contains(&package.name) {
            continue;
        }
        if let Err(why) = runs(package, target, &user_args) {
            plan.skipped
                .push(Note::new(target.describe(&package.name), why));
            continue;
        }
        let test_name = name(definition).to_owned();
        selected.push(Selected {
            id: test_name.clone(),
            target: target.describe(&package.name),
            confidence: confidence(hit),
            why: hit.why.clone(),
        });
        if packages.contains(&package.name) {
            continue;
        }
        let key = (package.name.clone(), target.id());
        if !target.harness {
            unfiltered.insert(key);
            continue;
        }
        let attributes = texts
            .get(&definition.location.file)
            .map(|text| {
                text.lines()
                    .skip(definition.location.start.saturating_sub(1))
                    .take(
                        definition
                            .declaration
                            .saturating_sub(definition.location.start)
                            + 1,
                    )
                    .any(|line| line.contains("rstest") || line.contains("test_case"))
            })
            .unwrap_or(false);
        plain &= !attributes;
        named.entry(key).or_default().push(test_name);
    }
    let mut select_whole_target = |package: &Package,
                                   target: &Target,
                                   conf: &'static str,
                                   why: String,
                                   force_select: bool| {
        match runs(package, target, &user_args) {
            Ok(()) => {
                let key = (package.name.clone(), target.id());
                let inserted = !packages.contains(&package.name) && unfiltered.insert(key);
                if force_select || inserted {
                    selected.push(Selected {
                        id: format!("{} (whole target)", target.src),
                        target: target.describe(&package.name),
                        confidence: conf,
                        why,
                    });
                }
                true
            }
            Err(skip) => {
                plan.skipped
                    .push(Note::new(target.describe(&package.name), skip));
                false
            }
        }
    };
    // Test files reached at file scope run in full: their tests use the change
    // in ways the index did not link to a test definition.
    for (file, hit) in &files {
        for package in cargo
            .packages
            .iter()
            .filter(|p| cargo.scope.contains(&p.name))
        {
            for target in package
                .targets
                .iter()
                .filter(|t| &t.src == file && t.flag().is_some())
            {
                select_whole_target(package, target, confidence(hit), hit.why.clone(), true);
            }
        }
    }
    // Black-box and opaque targets in packages the change reaches.
    for package in cargo
        .packages
        .iter()
        .filter(|p| cargo.scope.contains(&p.name) && !packages.contains(&p.name))
    {
        for target in package.targets.iter().filter(|t| t.kind == "test") {
            let Some(text) = texts.get(&target.src).map(str::to_owned) else {
                continue;
            };
            let mut why = None;
            for bin in black_box_bins(&text) {
                let owner = cargo
                    .packages
                    .iter()
                    .find(|candidate| {
                        candidate
                            .targets
                            .iter()
                            .any(|t| t.kind == "bin" && t.name == bin)
                    })
                    .map_or(package.name.as_str(), |owner| owner.name.as_str());
                if cargo
                    .closure(owner)
                    .iter()
                    .any(|name| touched.contains(name))
                {
                    why = Some(format!(
                        "{} runs the {bin} binary, which the change reaches",
                        target.src
                    ));
                    break;
                }
            }
            if why.is_none() && touched_or_dependents.contains(&package.name) {
                if !target.harness {
                    why = Some(format!("{} uses a custom test harness", target.src));
                } else if test_attributes(&text)
                    > test_counts.get(target.src.as_str()).copied().unwrap_or(0)
                {
                    why = Some(format!(
                        "{} has tests the index cannot see, such as ones a macro generates",
                        target.src
                    ));
                }
            }
            if let Some(why) = why {
                select_whole_target(package, target, "scope", why, false);
            }
        }
    }
    for ((package_name, target_id), reason) in whole_targets {
        if !packages.contains(package_name)
            && let Some(package) = cargo.package(package_name)
            && let Some(target) = package.target_by_id(target_id)
            && select_whole_target(package, target, "scope", reason.message.clone(), false)
        {
            plan.reasons.push(reason.clone());
        }
    }
    // Too many names collapse to whole targets.
    let name_count: usize = named.values().map(Vec::len).sum();
    let name_bytes: usize = named.values().flatten().map(|name| name.len() + 1).sum();
    if name_count > MAX_NAMES || name_bytes > MAX_ARGV_BYTES {
        unfiltered.extend(named.keys().cloned());
        named.clear();
    }
    for key in &unfiltered {
        named.remove(key);
    }

    let target_flags = |keys: &BTreeSet<(String, String)>| -> Vec<String> {
        let mut flags = Vec::new();
        let packages: BTreeSet<&str> = keys.iter().map(|(p, _)| p.as_str()).collect();
        push_package_flags(&mut flags, packages);
        let mut seen = BTreeSet::new();
        for (package, target) in keys {
            if let Some(package) = cargo.package(package)
                && let Some(target) = package
                    .targets
                    .iter()
                    .find(|t| &t.id() == target && t.build_flag().is_some())
                && let Some(flag) = target.build_flag()
                && seen.insert(flag.clone())
            {
                flags.extend(flag);
            }
        }
        flags
    };
    let target_key = |package: &str, target: &str| -> String {
        cargo
            .package(package)
            .and_then(|p| p.target_by_id(target))
            .map(|t| {
                if runner.kind == Kind::Nextest {
                    t.nextest_id(package)
                } else {
                    t.name.replace('-', "_")
                }
            })
            .unwrap_or_else(|| {
                let fallback = target.rsplit(':').next().unwrap_or(target);
                if runner.kind == Kind::Nextest {
                    format!("{package}::{fallback}")
                } else {
                    fallback.replace('-', "_")
                }
            })
    };

    if !packages.is_empty() {
        let mut flags = Vec::new();
        push_package_flags(&mut flags, &packages);
        plan.steps.push(Step::new(
            StepKind::Package,
            cargo_argv(&runner.base, &flags, &[]),
        ));
    }
    // Compile coverage rides along with the filtered step.
    let mut filtered: BTreeSet<(String, String)> = named.keys().cloned().collect();
    let coverage: BTreeSet<(String, String)> = build
        .iter()
        .filter(|(package, _)| !packages.contains(package))
        .filter(|key| !unfiltered.contains(*key))
        .cloned()
        .collect();
    if !filtered.is_empty() {
        filtered.extend(coverage.iter().cloned());
        let mut names: Vec<String> = named.values().flatten().cloned().collect();
        names.sort();
        names.dedup();
        let mut test_args = names.clone();
        if plain {
            test_args.push("--exact".into());
        }
        let mut step = Step::new(
            StepKind::Filtered,
            cargo_argv(&runner.base, &target_flags(&filtered), &test_args),
        );
        let mut widen_keys = BTreeMap::<String, BTreeSet<(String, String)>>::new();
        for ((package, target), list) in &named {
            let key = target_key(package, target);
            step.names
                .entry(key.clone())
                .or_default()
                .extend(list.iter().cloned());
            widen_keys
                .entry(key)
                .or_default()
                .insert((package.clone(), target.clone()));
        }
        for names_list in step.names.values_mut() {
            names_list.sort();
            names_list.dedup();
        }
        for (key, keys) in widen_keys {
            step.widen.insert(key, target_flags(&keys));
        }
        plan.steps.push(step);
    }
    if !unfiltered.is_empty() {
        plan.steps.push(Step::new(
            StepKind::Unfiltered,
            cargo_argv(&runner.base, &target_flags(&unfiltered), &[]),
        ));
    }
    // Doctests: the examples in reached library items' docs, and examples a
    // change reaches elsewhere, such as changed docs or an included README.
    // Documentation that cannot be read runs its crate's doctests unfiltered.
    let mut doc_packages = BTreeSet::new();
    // Test name filter → (shown id, confidence, why).
    let mut doc_paths = BTreeMap::<String, (String, &'static str, String)>::new();
    let mut doc_crates = BTreeMap::<String, String>::new();
    let runs_doctests = |package: &Package, target: &Target| {
        runner.kind == Kind::Cargo
            && target.is_lib()
            && target.doctest
            && cargo.scope.contains(&package.name)
            && !packages.contains(&package.name)
    };
    let lib_of = |file: &str| {
        definitions
            .iter()
            .filter(|d| d.location.file == file)
            .find_map(|d| target_of(cargo, d))
            .or_else(|| {
                let package = cargo.owner(file)?;
                Some((package, package.targets.iter().find(|t| t.is_lib())?))
            })
    };
    let mut reached_ids: BTreeSet<usize> = BTreeSet::new();
    for seed in &analysis.seeds {
        if !seed.cfg_test_container {
            reached_ids.insert(seed.id);
            reached_ids.extend(seed.dependents.keys().copied());
        }
    }
    for id in reached_ids {
        let definition = &definitions[id];
        let file = &definition.location.file;
        if definition.test || !in_scope(runner, file) {
            continue;
        }
        let Some((package, target)) = target_of(cargo, definition) else {
            continue;
        };
        if !runs_doctests(package, target) {
            continue;
        }
        // An item's docs start its span, so an undocumented item needs no parse.
        let documented = texts.get(file).is_some_and(|text| {
            text.lines()
                .skip(definition.location.start.saturating_sub(1))
                .take(
                    definition
                        .declaration
                        .saturating_sub(definition.location.start),
                )
                .any(doc_like)
        });
        let Some(docs) = texts.docs(file).filter(|_| documented) else {
            continue;
        };
        let mut run = None;
        for group in docs.outer(definition.location.start, definition.declaration) {
            match doc_run(&mut texts, file, group, analysis.run_ignored) {
                Some(DocRun::Crate) => run = Some(DocRun::Crate),
                Some(DocRun::Examples) if run.is_none() => run = Some(DocRun::Examples),
                _ => {}
            }
        }
        match run {
            Some(DocRun::Crate) => {
                doc_crates.entry(package.name.clone()).or_insert_with(|| {
                    format!(
                        "documentation Justless cannot read on reached item {}",
                        name(definition)
                    )
                });
            }
            Some(DocRun::Examples) => {
                doc_packages.insert(package.name.clone());
                doc_paths.insert(
                    doc_filter(definition),
                    (
                        name(definition).to_owned(),
                        "exact",
                        "documentation example on a reached item".to_owned(),
                    ),
                );
            }
            None => {}
        }
    }
    // Examples elsewhere that a change reaches.
    for ((file, item), why) in &analysis.docs.examples {
        if !in_scope(runner, file) {
            continue;
        }
        let owner = match item {
            Some(id) => target_of(cargo, &definitions[*id]),
            None => lib_of(file),
        };
        let Some((package, target)) = owner else {
            continue;
        };
        if !runs_doctests(package, target) {
            continue;
        }
        // Doctests are named `reports/src/lib.rs - stats::peak (line 3)`, or
        // without an item for a file's own docs.
        let (filter, id) = match item {
            Some(id) => (
                doc_filter(&definitions[*id]),
                name(&definitions[*id]).to_owned(),
            ),
            None => {
                let within = file
                    .strip_prefix(&package.dir)
                    .map_or(file.as_str(), |rest| rest.trim_start_matches('/'));
                (format!("{within} - "), within.to_owned())
            }
        };
        doc_packages.insert(package.name.clone());
        doc_paths
            .entry(filter)
            .or_insert((id, "mention", why.clone()));
    }
    for (file, why) in &analysis.docs.crates {
        if !in_scope(runner, file) {
            continue;
        }
        if let Some((package, target)) = lib_of(file)
            && runs_doctests(package, target)
        {
            doc_crates
                .entry(package.name.clone())
                .or_insert_with(|| why.clone());
        }
    }
    // A crate whose doctests all run needs no filtered step of its own.
    doc_packages.retain(|package| !doc_crates.contains_key(package));
    if !doc_packages.is_empty() {
        let mut flags = Vec::new();
        push_package_flags(&mut flags, &doc_packages);
        flags.push("--doc".into());
        let filters: Vec<String> = doc_paths.keys().cloned().collect();
        for (id, confidence, why) in doc_paths.values() {
            selected.push(Selected {
                id: format!("{id} (doctest)"),
                target: "--doc".into(),
                confidence,
                why: why.clone(),
            });
        }
        // Run a filter that matches no doctest as the crates' whole doctests.
        let mut step = Step::new(
            StepKind::Doctests,
            cargo_argv(&runner.base, &flags, &filters),
        );
        step.widen = BTreeMap::from([("--doc".to_owned(), flags)]);
        step.filters = filters;
        plan.steps.push(step);
    }
    if !doc_crates.is_empty() {
        let mut flags = Vec::new();
        for (package, why) in &doc_crates {
            selected.push(Selected {
                id: format!("{package} (all doctests)"),
                target: "--doc".into(),
                confidence: "possible",
                why: why.clone(),
            });
        }
        push_package_flags(&mut flags, doc_crates.keys());
        flags.push("--doc".into());
        plan.steps.push(Step::new(
            StepKind::Doctests,
            cargo_argv(&runner.base, &flags, &[]),
        ));
    }
    // Changed targets with no test step still build, as the full suite would.
    if filtered.is_empty() && !coverage.is_empty() {
        let only = plan.steps.is_empty();
        let mut argv = cargo_argv(&runner.base, &target_flags(&coverage), &[]);
        let at = argv
            .iter()
            .position(|word| word == "--")
            .unwrap_or(argv.len());
        argv.insert(at, "--no-run".into());
        let mut step = Step::new(StepKind::Build, argv);
        step.built = coverage
            .iter()
            .filter_map(|(package, target)| {
                let package = cargo.package(package)?;
                let target = package
                    .targets
                    .iter()
                    .find(|t| &t.id() == target && t.build_flag().is_some())?;
                Some(target.describe(&package.name))
            })
            .collect();
        plan.steps.push(step);
        if only {
            plan.mode = Mode::BuildOnly;
        }
    }
    if plan.steps.is_empty() {
        plan.mode = Mode::Nothing;
    }
    // Counts: whole packages and whole targets count every indexed test in them.
    let mut count = 0;
    let mut chosen_targets = BTreeSet::new();
    for definition in definitions.iter().filter(|d| d.test) {
        let Some((package, target)) = target_of(cargo, definition) else {
            continue;
        };
        if !cargo.scope.contains(&package.name) || runs(package, target, &user_args).is_err() {
            continue;
        }
        let key = (package.name.clone(), target.id());
        let whole = packages.contains(&package.name) || unfiltered.contains(&key);
        let by_name = named
            .get(&key)
            .is_some_and(|names| names.iter().any(|n| n == name(definition)));
        if whole || by_name {
            count += 1;
            chosen_targets.insert(key);
        }
    }
    selected.sort_by(|a, b| (&a.target, &a.id).cmp(&(&b.target, &b.id)));
    selected.dedup_by(|a, b| a.target == b.target && a.id == b.id);
    sort_dedup_notes(&mut plan.skipped);
    plan.indexed = indexed;
    plan.selected = count;
    plan.targets = Some((chosen_targets.len(), test_targets.len()));
    plan.tests = selected;
    plan
}

fn package_targets(cargo: &Cargo, package: &str, args: &[String]) -> Vec<(String, String)> {
    cargo
        .package(package)
        .map(|p| {
            p.targets
                .iter()
                .filter(|t| t.flag().is_some() && runs(p, t, args).is_ok())
                .map(|t| (p.name.clone(), t.id()))
                .collect()
        })
        .unwrap_or_default()
}

/// Binaries an integration test runs: `CARGO_BIN_EXE_<name>` or `cargo_bin("<name>")`.
fn black_box_bins(text: &str) -> BTreeSet<String> {
    let mut bins = BTreeSet::new();
    for (marker, close) in [
        ("CARGO_BIN_EXE_", None),
        ("cargo_bin(\"", Some('"')),
        ("cargo_bin!(\"", Some('"')),
    ] {
        for (at, _) in text.match_indices(marker) {
            let rest = &text[at + marker.len()..];
            let bin: String = match close {
                Some(close) => rest.chars().take_while(|&c| c != close).collect(),
                None => rest
                    .chars()
                    .take_while(|&c| is_ident(c) || c == '-')
                    .collect(),
            };
            if !bin.is_empty() {
                bins.insert(bin);
            }
        }
    }
    bins
}

/// Python module path for a file under the runner root, such as `billing.rates`.
fn dotted(relative: &str) -> Option<String> {
    let stem = relative.strip_suffix(".py")?;
    let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
    let stem = stem.strip_prefix("src/").unwrap_or(stem);
    (!stem.is_empty()).then(|| stem.replace('/', "."))
}

/// Maximum transitive `__init__.py` re-export hops before conservatively falling back.
const MAX_PY_REEXPORT_HOPS: usize = 8;

#[derive(Clone, Debug)]
enum PyReexportKind {
    /// `from .mod import orig [as exported]`
    Symbol { orig: String, exported: String },
    /// `from . import mod [as exported]` or `import pkg.mod [as exported]`
    Submodule { exported: String },
    /// `from .mod import *`
    Star,
}

#[derive(Clone, Debug)]
struct PyReexportEdge {
    package: String,
    init_file: String,
    line: usize,
    kind: PyReexportKind,
}

#[derive(Default)]
struct PyInitInfo {
    file: String,
    /// Dynamic `__all__` / `importlib` / `__import__` / PEP 562 `__getattr__` found in this `__init__.py`.
    dynamic_reasons: Vec<Reason>,
    /// `(line, raw_source)` for `from <source> import *` whose source could not be resolved in workspace.
    unresolved_star: Vec<(usize, String)>,
    /// `(line, target_module)` for resolved `from <source> import *`.
    star_sources: Vec<(usize, String)>,
}

#[derive(Default)]
struct PyFileImports {
    /// `(resolved_module, imported_original_names, has_star)` from `from ... import ...`.
    from_imports: Vec<(String, Vec<String>, bool)>,
    /// `resolved_module` from `import ...`.
    module_imports: Vec<String>,
}

#[derive(Default)]
struct PyReach {
    /// `collectable_test_file -> why`.
    test_files: BTreeMap<String, String>,
    /// Conservative fallback reasons (dynamic `__all__`, `importlib`, star-import ambiguity, hop cap).
    reasons: Vec<Reason>,
}

struct PyReexportGraph {
    file_by_module: HashMap<String, String>,
    module_by_file: HashMap<String, String>,
    /// Package dotted name -> `.../__init__.py` parsed facts.
    inits: BTreeMap<String, PyInitInfo>,
    /// `source_module -> [re-export edges in __init__.py files]`.
    edges: HashMap<String, Vec<PyReexportEdge>>,
    /// Non-test, non-`__init__.py` files containing `from <target_mod> import *`.
    star_importers: HashMap<String, Vec<(String, usize)>>,
    /// Non-`__init__.py` `.py` files defining dynamic `__all__` (`file -> line`).
    dynamic_all_files: HashMap<String, usize>,
    /// Parsed imports & cached full text for collectable pytest test files.
    test_candidates: Vec<(String, PyFileImports, String)>,
}

impl PyReexportGraph {
    fn build(workspace: &Workspace, index: &Index, runner: &Runner) -> Self {
        let mut texts = Texts::new(workspace);
        let mut file_by_module = HashMap::<String, String>::new();
        let mut module_by_file = HashMap::<String, String>::new();
        let mut py_files: Vec<String> = index
            .files
            .keys()
            .filter(|f| f.ends_with(".py") && runner.contains(f))
            .cloned()
            .collect();
        py_files.sort();
        for file in &py_files {
            let rel = runner.relative(file);
            let Some(mod_name) = dotted(rel) else {
                continue;
            };
            if file_name(file) == "__init__.py" && !rel.ends_with("/__init__.py") {
                continue;
            }
            let is_init = file_name(file) == "__init__.py";
            if is_init || !file_by_module.contains_key(&mod_name) {
                file_by_module.insert(mod_name.clone(), file.clone());
            }
            module_by_file.insert(file.clone(), mod_name);
        }

        let mut inits = BTreeMap::<String, PyInitInfo>::new();
        let mut edges = HashMap::<String, Vec<PyReexportEdge>>::new();
        let mut star_importers = HashMap::<String, Vec<(String, usize)>>::new();
        let mut dynamic_all_files = HashMap::<String, usize>::new();
        let mut test_candidates = Vec::new();

        for file in &py_files {
            let Some(text) = texts.get(file).map(str::to_owned) else {
                continue;
            };
            let rel = runner.relative(file);
            let is_init = file_name(file) == "__init__.py" && rel.ends_with("/__init__.py");
            let file_mod = module_by_file.get(file).map(String::as_str);
            let pkg_context = if is_init {
                file_mod.unwrap_or("")
            } else {
                file_mod
                    .and_then(|m| m.rsplit_once('.').map(|(pkg, _)| pkg))
                    .unwrap_or("")
            };
            let stmts = py_logical_statements(&text);

            if is_init && let Some(pkg) = file_mod {
                let mut info = PyInitInfo {
                    file: file.clone(),
                    ..PyInitInfo::default()
                };
                let mut bound_submodules = HashMap::<String, String>::new();
                for (line, at_col_zero, raw_stmt) in &stmts {
                    let code = strip_py_strings(raw_stmt);
                    let trimmed = code.trim();
                    if let Some(reason) =
                        py_dynamic_import_reason(file, *line, *at_col_zero, trimmed)
                    {
                        info.dynamic_reasons.push(reason);
                    }
                    if let Some(reason) = py_dynamic_all_reason(file, *line, raw_stmt.trim()) {
                        info.dynamic_reasons.push(reason);
                    }
                    if let Some(parsed) = parse_py_import_stmt(trimmed) {
                        match parsed {
                            PyImportStmt::From { source, items } => {
                                let resolved = resolve_py_module(pkg_context, &source);
                                match items {
                                    PyFromItems::Star => {
                                        if let Some(target_mod) =
                                            resolved.filter(|m| file_by_module.contains_key(m))
                                        {
                                            info.star_sources.push((*line, target_mod.clone()));
                                            edges.entry(target_mod).or_default().push(
                                                PyReexportEdge {
                                                    package: pkg.to_owned(),
                                                    init_file: file.clone(),
                                                    line: *line,
                                                    kind: PyReexportKind::Star,
                                                },
                                            );
                                        } else {
                                            info.unresolved_star.push((*line, source));
                                        }
                                    }
                                    PyFromItems::Named(pairs) => {
                                        for (orig, exported) in pairs {
                                            let sub_candidate = resolved.as_ref().map(|base| {
                                                if base.is_empty() {
                                                    orig.clone()
                                                } else {
                                                    format!("{base}.{orig}")
                                                }
                                            });
                                            if let Some(sub_mod) = sub_candidate
                                                .filter(|m| file_by_module.contains_key(m))
                                            {
                                                bound_submodules
                                                    .insert(exported.clone(), sub_mod.clone());
                                                edges.entry(sub_mod).or_default().push(
                                                    PyReexportEdge {
                                                        package: pkg.to_owned(),
                                                        init_file: file.clone(),
                                                        line: *line,
                                                        kind: PyReexportKind::Submodule {
                                                            exported: exported.clone(),
                                                        },
                                                    },
                                                );
                                            }
                                            if let Some(target_mod) = resolved
                                                .as_ref()
                                                .filter(|m| file_by_module.contains_key(*m))
                                            {
                                                edges.entry(target_mod.clone()).or_default().push(
                                                    PyReexportEdge {
                                                        package: pkg.to_owned(),
                                                        init_file: file.clone(),
                                                        line: *line,
                                                        kind: PyReexportKind::Symbol {
                                                            orig,
                                                            exported,
                                                        },
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            PyImportStmt::Import(pairs) => {
                                for (mod_path, alias_opt) in pairs {
                                    if !file_by_module.contains_key(&mod_path) {
                                        continue;
                                    }
                                    if let Some(alias) = alias_opt {
                                        bound_submodules.insert(alias.clone(), mod_path.clone());
                                        edges.entry(mod_path).or_default().push(PyReexportEdge {
                                            package: pkg.to_owned(),
                                            init_file: file.clone(),
                                            line: *line,
                                            kind: PyReexportKind::Submodule { exported: alias },
                                        });
                                    } else if let Some(rest) =
                                        mod_path.strip_prefix(pkg).and_then(|s| s.strip_prefix('.'))
                                    {
                                        let child =
                                            rest.split('.').next().unwrap_or(rest).to_owned();
                                        edges.entry(mod_path).or_default().push(PyReexportEdge {
                                            package: pkg.to_owned(),
                                            init_file: file.clone(),
                                            line: *line,
                                            kind: PyReexportKind::Submodule { exported: child },
                                        });
                                    }
                                }
                            }
                        }
                    } else if *at_col_zero
                        && let Some((lhs, obj, attr)) = parse_py_attr_alias(trimmed)
                        && let Some(source_mod) = bound_submodules.get(obj)
                    {
                        edges
                            .entry(source_mod.clone())
                            .or_default()
                            .push(PyReexportEdge {
                                package: pkg.to_owned(),
                                init_file: file.clone(),
                                line: *line,
                                kind: PyReexportKind::Symbol {
                                    orig: attr.to_owned(),
                                    exported: lhs.to_owned(),
                                },
                            });
                    }
                }
                inits.insert(pkg.to_owned(), info);
                continue;
            }

            let is_test = runner.pytest_collects(file);
            let mut file_imports = PyFileImports::default();
            for (line, _, raw_stmt) in &stmts {
                if !is_test && py_dynamic_all_reason(file, *line, raw_stmt.trim()).is_some() {
                    dynamic_all_files.entry(file.clone()).or_insert(*line);
                }
                let code = strip_py_strings(raw_stmt);
                let trimmed = code.trim();
                let Some(parsed) = parse_py_import_stmt(trimmed) else {
                    continue;
                };
                match parsed {
                    PyImportStmt::From { source, items } => {
                        let Some(target_mod) = resolve_py_module(pkg_context, &source) else {
                            continue;
                        };
                        match items {
                            PyFromItems::Star => {
                                if is_test {
                                    file_imports
                                        .from_imports
                                        .push((target_mod, Vec::new(), true));
                                } else if file_by_module.contains_key(&target_mod) {
                                    star_importers
                                        .entry(target_mod)
                                        .or_default()
                                        .push((file.clone(), *line));
                                }
                            }
                            PyFromItems::Named(pairs) if is_test => {
                                let names: Vec<String> =
                                    pairs.into_iter().map(|(orig, _)| orig).collect();
                                file_imports.from_imports.push((target_mod, names, false));
                            }
                            PyFromItems::Named(_) => {}
                        }
                    }
                    PyImportStmt::Import(pairs) if is_test => {
                        for (mod_path, alias_opt) in pairs {
                            if alias_opt.is_none() {
                                let mut cur = mod_path.as_str();
                                while let Some((parent, _)) = cur.rsplit_once('.') {
                                    file_imports.module_imports.push(parent.to_owned());
                                    cur = parent;
                                }
                            }
                            file_imports.module_imports.push(mod_path);
                        }
                    }
                    PyImportStmt::Import(_) => {}
                }
            }
            if is_test {
                test_candidates.push((file.clone(), file_imports, text));
            }
        }

        Self {
            file_by_module,
            module_by_file,
            inits,
            edges,
            star_importers,
            dynamic_all_files,
            test_candidates,
        }
    }

    /// Dynamic `__all__`, `importlib`, or relative unresolved `*` guards on
    /// ancestor package `__init__.py` files of changed non-test Python files.
    fn ancestor_dynamic_reasons(&self, changed_py: &[String]) -> Vec<Reason> {
        let mut reasons = Vec::new();
        let mut checked = HashSet::<&str>::new();
        for file in changed_py {
            let Some(mod_name) = self.module_by_file.get(file) else {
                continue;
            };
            let mut cur = mod_name.as_str();
            loop {
                if let Some(info) = self.inits.get(cur)
                    && checked.insert(cur)
                {
                    reasons.extend(info.dynamic_reasons.iter().cloned());
                    for (line, source) in &info.unresolved_star {
                        if source.starts_with('.') {
                            reasons.push(Reason::new(
                                "reexport",
                                format!(
                                    "{}:{line} has unresolved star import 'from {source} import *'",
                                    info.file
                                ),
                            ));
                        }
                    }
                }
                let Some((parent, _)) = cur.rsplit_once('.') else {
                    break;
                };
                cur = parent;
            }
        }
        reasons
    }

    fn reach(&self, index: &Index, starts: &[(String, Option<String>)]) -> PyReach {
        #[derive(Default)]
        struct ReachedMod {
            is_start: bool,
            whole: Option<String>,
            symbols: BTreeMap<String, String>,
            submodules: BTreeMap<String, String>,
        }

        let mut out = PyReach::default();
        let mut start_files = HashSet::<&str>::new();
        let mut reached = BTreeMap::<String, ReachedMod>::new();
        let mut touched_inits = BTreeSet::<String>::new();
        let mut visited = HashSet::<(String, Option<String>)>::new();
        let mut queue = VecDeque::<(String, Option<String>, usize, String)>::new();

        for (file, sym) in starts {
            start_files.insert(file.as_str());
            let Some(mod_name) = self.module_by_file.get(file) else {
                continue;
            };
            let entry = reached.entry(mod_name.clone()).or_default();
            entry.is_start = true;
            let why = match sym {
                Some(s) => {
                    let w = format!("{s} changed in {file}");
                    entry.symbols.entry(s.clone()).or_insert_with(|| w.clone());
                    w
                }
                None => {
                    let w = format!("{mod_name} changed in {file}");
                    entry.whole.get_or_insert_with(|| w.clone());
                    w
                }
            };
            if self.inits.contains_key(mod_name) {
                touched_inits.insert(mod_name.clone());
            }
            if visited.insert((mod_name.clone(), sym.clone())) {
                queue.push_back((mod_name.clone(), sym.clone(), 0, why));
            }
        }

        while let Some((cur_mod, cur_sym, hops, cur_why)) = queue.pop_front() {
            let Some(outgoing) = self.edges.get(&cur_mod) else {
                continue;
            };
            for edge in outgoing {
                let next_state: Option<(Option<String>, bool, String)> = match (
                    &cur_sym, &edge.kind,
                ) {
                    (Some(sym), PyReexportKind::Symbol { orig, exported }) if orig == sym => {
                        let why = format!(
                            "re-exported as {exported} via {}:{} · {cur_why}",
                            edge.init_file, edge.line
                        );
                        Some((Some(exported.clone()), false, why))
                    }
                    (None, PyReexportKind::Symbol { exported, .. }) => {
                        let why = format!(
                            "re-exported as {exported} via {}:{} · {cur_why}",
                            edge.init_file, edge.line
                        );
                        Some((Some(exported.clone()), false, why))
                    }
                    (Some(sym), PyReexportKind::Star) => {
                        if let Some(src_file) = self.file_by_module.get(&cur_mod)
                            && let Some(&all_line) = self.dynamic_all_files.get(src_file)
                        {
                            out.reasons.push(Reason::new(
                                "dynamic-all",
                                format!(
                                    "{src_file}:{all_line} defines dynamic __all__ re-exported by 'from ... import *' in {}:{}",
                                    edge.init_file, edge.line
                                ),
                            ));
                        }
                        if let Some(cur_file) = self.file_by_module.get(&cur_mod)
                            && py_file_defines_top_level(index, cur_file, sym)
                            && let Some(init_info) = self.inits.get(&edge.package)
                        {
                            for (_, other_mod) in &init_info.star_sources {
                                if other_mod != &cur_mod
                                    && let Some(other_file) = self.file_by_module.get(other_mod)
                                    && py_file_defines_top_level(index, other_file, sym)
                                {
                                    out.reasons.push(Reason::new(
                                        "reexport",
                                        format!(
                                            "{}:{} star-imports from {cur_mod} and {other_mod}, both of which define {sym}",
                                            edge.init_file, edge.line
                                        ),
                                    ));
                                }
                            }
                        }
                        let why = format!(
                            "re-exported via star import at {}:{} · {cur_why}",
                            edge.init_file, edge.line
                        );
                        Some((Some(sym.clone()), false, why))
                    }
                    (None, PyReexportKind::Star) => {
                        if let Some(src_file) = self.file_by_module.get(&cur_mod)
                            && let Some(&all_line) = self.dynamic_all_files.get(src_file)
                        {
                            out.reasons.push(Reason::new(
                                "dynamic-all",
                                format!(
                                    "{src_file}:{all_line} defines dynamic __all__ re-exported by 'from ... import *' in {}:{}",
                                    edge.init_file, edge.line
                                ),
                            ));
                        }
                        let why = format!(
                            "re-exported via star import at {}:{} · {cur_why}",
                            edge.init_file, edge.line
                        );
                        Some((None, false, why))
                    }
                    (_, PyReexportKind::Submodule { exported }) => {
                        let why = format!(
                            "submodule {exported} re-exported via {}:{} · {cur_why}",
                            edge.init_file, edge.line
                        );
                        Some((Some(exported.clone()), true, why))
                    }
                    _ => None,
                };
                let Some((next_sym, is_submodule, next_why)) = next_state else {
                    continue;
                };
                touched_inits.insert(edge.package.clone());
                if hops >= MAX_PY_REEXPORT_HOPS {
                    out.reasons.push(Reason::new(
                        "walk-capped",
                        format!(
                            "Python __init__.py re-export chain from {cur_mod} through {} exceeded {MAX_PY_REEXPORT_HOPS} hops",
                            edge.init_file
                        ),
                    ));
                    continue;
                }
                let entry = reached.entry(edge.package.clone()).or_default();
                match (&next_sym, is_submodule) {
                    (Some(sub), true) => {
                        entry
                            .submodules
                            .entry(sub.clone())
                            .or_insert_with(|| next_why.clone());
                        if let Some(orig_sym) = &cur_sym {
                            entry
                                .symbols
                                .entry(orig_sym.clone())
                                .or_insert_with(|| next_why.clone());
                        }
                    }
                    (Some(sym), false) => {
                        entry
                            .symbols
                            .entry(sym.clone())
                            .or_insert_with(|| next_why.clone());
                    }
                    (None, _) => {
                        entry.whole.get_or_insert_with(|| next_why.clone());
                    }
                }
                if visited.insert((edge.package.clone(), next_sym.clone())) {
                    queue.push_back((edge.package.clone(), next_sym, hops + 1, next_why));
                }
            }
        }

        // Conservative guards on every touched `__init__.py` and non-test star importer.
        for pkg in &touched_inits {
            if let Some(info) = self.inits.get(pkg) {
                out.reasons.extend(info.dynamic_reasons.iter().cloned());
                for (line, source) in &info.unresolved_star {
                    out.reasons.push(Reason::new(
                        "reexport",
                        format!(
                            "{}:{line} has unresolved star import 'from {source} import *'",
                            info.file
                        ),
                    ));
                }
            }
        }
        for mod_name in reached.keys() {
            if let Some(importers) = self.star_importers.get(mod_name) {
                for (importer_file, line) in importers {
                    out.reasons.push(Reason::new(
                        "reexport",
                        format!(
                            "{importer_file}:{line} star-imports 'from {mod_name} import *', which cannot be traced transitively"
                        ),
                    ));
                }
            }
        }

        // Match collectable pytest test files against all reached packages/modules.
        for (reached_mod, state) in &reached {
            let parent_leaf = reached_mod.rsplit_once('.');
            for (candidate, imports, text) in &self.test_candidates {
                if start_files.contains(candidate.as_str()) {
                    continue;
                }
                if out.test_files.contains_key(candidate) {
                    continue;
                }
                let mut matched_why: Option<String> = None;

                // 1. `from <reached_mod> import ...`
                for (imp_mod, imp_names, has_star) in &imports.from_imports {
                    if imp_mod == reached_mod {
                        if let Some(why) = &state.whole {
                            matched_why = Some(format!("imports from {reached_mod} ({why})"));
                            break;
                        }
                        if *has_star
                            && let Some((_, why)) =
                                state.symbols.iter().chain(state.submodules.iter()).next()
                        {
                            matched_why = Some(format!("imports * from {reached_mod} ({why})"));
                            break;
                        }
                        for name in imp_names {
                            if let Some(why) = state
                                .symbols
                                .get(name)
                                .or_else(|| state.submodules.get(name))
                            {
                                matched_why =
                                    Some(format!("imports {name} from {reached_mod} ({why})"));
                                break;
                            }
                        }
                        if matched_why.is_some() {
                            break;
                        }
                    } else if let Some((parent, leaf)) = parent_leaf
                        && imp_mod == parent
                        && imp_names.iter().any(|n| n == leaf)
                    {
                        if let Some(why) = &state.whole {
                            matched_why = Some(format!("imports {leaf} from {parent} ({why})"));
                            break;
                        }
                        if let Some((sym, why)) = state
                            .symbols
                            .iter()
                            .chain(state.submodules.iter())
                            .find(|(sym, _)| has_word(text, sym))
                        {
                            matched_why = Some(format!(
                                "imports {leaf} from {parent} and references {sym} ({why})"
                            ));
                            break;
                        }
                    }
                }

                // 2. `import <reached_mod>` (or `import <reached_mod> as ...`)
                if matched_why.is_none() && imports.module_imports.iter().any(|m| m == reached_mod)
                {
                    if let Some(why) = &state.whole {
                        matched_why = Some(format!("imports {reached_mod} ({why})"));
                    } else if let Some((sym, why)) = state
                        .symbols
                        .iter()
                        .chain(state.submodules.iter())
                        .find(|(sym, _)| has_word(text, sym))
                    {
                        matched_why = Some(format!(
                            "imports {reached_mod} and references {sym} ({why})"
                        ));
                    }
                }

                // 3. String-targeted patches like `mock.patch("pkg.changed_fn")` for
                //    transitively re-exported symbols on a package.
                if matched_why.is_none()
                    && !state.is_start
                    && let Some((sym, why)) = state
                        .symbols
                        .iter()
                        .find(|(sym, _)| text.contains(&format!("{reached_mod}.{sym}")))
                {
                    matched_why = Some(format!("references {reached_mod}.{sym} ({why})"));
                }

                if let Some(why) = matched_why {
                    out.test_files.insert(candidate.clone(), why);
                }
            }
        }
        out
    }
}

fn py_file_defines_top_level(index: &Index, file: &str, sym: &str) -> bool {
    index.definitions.iter().any(|def| {
        def.location.file == file
            && !matches!(def.kind.as_str(), "file" | "module" | "import" | "imports")
            && name(def).split("::").next() == Some(sym)
    })
}

fn is_py_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .enumerate()
            .all(|(i, c)| c == '_' || c.is_alphabetic() || (i > 0 && c.is_numeric()))
}

fn resolve_py_module(pkg_context: &str, source: &str) -> Option<String> {
    let source = source.trim();
    if source.is_empty() {
        return None;
    }
    let dots = source.bytes().take_while(|&b| b == b'.').count();
    let tail = &source[dots..];
    if dots == 0 {
        return (!tail.is_empty()).then(|| tail.to_owned());
    }
    if pkg_context.is_empty() {
        return None;
    }
    let pkg_parts: Vec<&str> = pkg_context.split('.').collect();
    if dots > pkg_parts.len() {
        return None;
    }
    let mut parts: Vec<&str> = pkg_parts[..pkg_parts.len() - (dots - 1)].to_vec();
    if !tail.is_empty() {
        parts.extend(tail.split('.').filter(|s| !s.is_empty()));
    }
    Some(parts.join("."))
}

enum PyFromItems {
    Star,
    Named(Vec<(String, String)>),
}

enum PyImportStmt {
    From { source: String, items: PyFromItems },
    Import(Vec<(String, Option<String>)>),
}

fn parse_py_import_stmt(stmt: &str) -> Option<PyImportStmt> {
    let stmt = stmt.trim();
    if let Some(after_from) = stmt.strip_prefix("from")
        && after_from
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '.')
    {
        let after_from = after_from.trim_start();
        let import_at = after_from
            .match_indices("import")
            .find(|&(at, _)| {
                let before_ok = at == 0
                    || after_from[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_whitespace());
                let after = &after_from[at + "import".len()..];
                let after_ok = after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '(' || c == '*');
                before_ok && after_ok
            })
            .map(|(at, _)| at)?;
        let source = after_from[..import_at].trim().to_owned();
        if source.is_empty() {
            return None;
        }
        let mut rest = after_from[import_at + "import".len()..].trim();
        if let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            rest = inner.trim();
        }
        if rest == "*" {
            return Some(PyImportStmt::From {
                source,
                items: PyFromItems::Star,
            });
        }
        let mut pairs = Vec::new();
        for part in rest.split(',') {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            match tokens.as_slice() {
                [orig] if is_py_ident(orig) => {
                    pairs.push(((*orig).to_owned(), (*orig).to_owned()));
                }
                [orig, "as", alias] if is_py_ident(orig) && is_py_ident(alias) => {
                    pairs.push(((*orig).to_owned(), (*alias).to_owned()));
                }
                _ => {}
            }
        }
        return (!pairs.is_empty()).then_some(PyImportStmt::From {
            source,
            items: PyFromItems::Named(pairs),
        });
    }
    if let Some(after_import) = stmt.strip_prefix("import")
        && after_import.chars().next().is_some_and(char::is_whitespace)
    {
        let mut pairs = Vec::new();
        for part in after_import.split(',') {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            match tokens.as_slice() {
                [mod_path] if mod_path.split('.').all(is_py_ident) => {
                    pairs.push(((*mod_path).to_owned(), None));
                }
                [mod_path, "as", alias]
                    if mod_path.split('.').all(is_py_ident) && is_py_ident(alias) =>
                {
                    pairs.push(((*mod_path).to_owned(), Some((*alias).to_owned())));
                }
                _ => {}
            }
        }
        return (!pairs.is_empty()).then_some(PyImportStmt::Import(pairs));
    }
    None
}

/// Parses a top-level attribute re-export assignment such as `fn = mod.fn`.
fn parse_py_attr_alias(stmt: &str) -> Option<(&str, &str, &str)> {
    let (lhs, rhs) = stmt.split_once('=')?;
    if rhs.starts_with('=')
        || lhs.ends_with(['!', '<', '>', '+', '-', '*', '/', '%', '&', '|', '^'])
    {
        return None;
    }
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if !is_py_ident(lhs) || lhs == "__all__" {
        return None;
    }
    let (obj, attr) = rhs.split_once('.')?;
    (is_py_ident(obj) && is_py_ident(attr)).then_some((lhs, obj, attr))
}

fn py_dynamic_import_reason(
    file: &str,
    line: usize,
    at_col_zero: bool,
    code_trimmed: &str,
) -> Option<Reason> {
    if code_trimmed.is_empty() {
        return None;
    }
    let uses_importlib = (code_trimmed.starts_with("import ") || code_trimmed.starts_with("from "))
        && has_word(code_trimmed, "importlib");
    if uses_importlib || code_trimmed.contains("importlib.") {
        return Some(Reason::new(
            "dynamic-import",
            format!("{file}:{line} uses importlib for dynamic module loading"),
        ));
    }
    if has_word(code_trimmed, "__import__") {
        return Some(Reason::new(
            "dynamic-import",
            format!("{file}:{line} calls __import__ for dynamic module loading"),
        ));
    }
    if code_trimmed.contains("pkgutil.iter_modules")
        || code_trimmed.contains("pkgutil.walk_packages")
    {
        return Some(Reason::new(
            "dynamic-import",
            format!("{file}:{line} uses pkgutil for dynamic module discovery"),
        ));
    }
    if at_col_zero && code_trimmed.starts_with("def __getattr__(") {
        return Some(Reason::new(
            "dynamic-import",
            format!("{file}:{line} defines module __getattr__ for dynamic attribute exports"),
        ));
    }
    None
}

fn py_dynamic_all_reason(file: &str, line: usize, raw_stmt: &str) -> Option<Reason> {
    let rest = raw_stmt.strip_prefix("__all__")?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    let after = rest.trim_start();
    if after.starts_with("+=")
        || after.starts_with(".extend(")
        || after.starts_with(".append(")
        || after.starts_with(".insert(")
        || after.starts_with(".remove(")
        || after.starts_with(".pop(")
    {
        return Some(Reason::new(
            "dynamic-all",
            format!("{file}:{line} mutates __all__ dynamically"),
        ));
    }
    let rhs = if let Some(after_eq) = after.strip_prefix('=') {
        if after_eq.starts_with('=') {
            return None;
        }
        after_eq.trim()
    } else if let Some(after_colon) = after.strip_prefix(':') {
        let (_, rhs) = after_colon.split_once('=')?;
        rhs.trim()
    } else {
        return None;
    };
    if !is_static_py_all_rhs(rhs) {
        return Some(Reason::new(
            "dynamic-all",
            format!("{file}:{line} defines dynamic __all__"),
        ));
    }
    None
}

/// Returns whether `rhs` of `__all__ = <rhs>` is a literal list/tuple of
/// static string constants (rejecting comprehensions, `+`, f-strings, variables).
fn is_static_py_all_rhs(rhs: &str) -> bool {
    let bytes = rhs.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let (open, close) = match bytes[0] {
        b'[' => (b'[', b']'),
        b'(' => (b'(', b')'),
        _ => return false,
    };
    if *bytes.last().unwrap() != close {
        return false;
    }
    // Verify the opening delimiter stays open until the final byte (rejects `["a"] + ["b"]`).
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            x if x == open => depth += 1,
            x if x == close => {
                depth -= 1;
                if depth == 0 && i + 1 < bytes.len() {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 || quote.is_some() {
        return false;
    }
    let inner = rhs[1..rhs.len() - 1].trim();
    if inner.is_empty() {
        return true;
    }
    // Walk comma-separated static string items.
    let ib = inner.as_bytes();
    let mut pos = 0;
    let mut expect_item = true;
    while pos < ib.len() {
        while pos < ib.len() && ib[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= ib.len() {
            break;
        }
        if !expect_item && ib[pos] == b',' {
            pos += 1;
            expect_item = true;
            continue;
        }
        // Adjacent string literal concatenation (`"a" "b"`) is allowed when `!expect_item`.
        // Optional static string prefix `r`, `u`, `b` (never `f`/`F`!).
        let prefix_start = pos;
        while pos < ib.len() && ib[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        let prefix = &inner[prefix_start..pos];
        if !matches!(
            prefix,
            "" | "r"
                | "R"
                | "u"
                | "U"
                | "b"
                | "B"
                | "rb"
                | "br"
                | "RB"
                | "BR"
                | "rB"
                | "Rb"
                | "bR"
                | "Br"
        ) {
            return false;
        }
        if pos >= ib.len() || !matches!(ib[pos], b'\'' | b'"') {
            return false;
        }
        let q = ib[pos];
        pos += 1;
        let mut closed = false;
        while pos < ib.len() {
            if ib[pos] == b'\\' {
                pos += 2;
                continue;
            }
            if ib[pos] == q {
                pos += 1;
                closed = true;
                break;
            }
            pos += 1;
        }
        if !closed {
            return false;
        }
        expect_item = false;
    }
    true
}

/// Replaces the interior of single/double-quoted string literals with empty
/// quotes so keyword checks (`importlib`, `__import__`, etc.) ignore strings.
fn strip_py_strings(stmt: &str) -> String {
    let bytes = stmt.as_bytes();
    let mut out = String::with_capacity(stmt.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            let q = b;
            out.push(q as char);
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    out.push(q as char);
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            let ch = stmt[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Joins Python logical statements across `(...)`/`[...]`/`{...}` and `\` line
/// continuations, strips `#` comments outside strings, collapses triple-quoted
/// strings to `""`, and splits `;`-separated statements.
/// Returns `(start_line_1based, started_at_column_zero, statement)`.
fn py_logical_statements(text: &str) -> Vec<(usize, bool, String)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut stmt_line = 1usize;
    let mut stmt_col_zero = true;
    let mut has_content = false;
    let mut line = 1usize;
    let mut col = 0usize;
    let mut depth = 0usize;
    let mut i = 0;

    let flush = |out: &mut Vec<(usize, bool, String)>,
                 cur: &mut String,
                 stmt_line: usize,
                 stmt_col_zero: bool,
                 has_content: &mut bool| {
        let trimmed = cur.trim();
        if !trimmed.is_empty() {
            out.push((stmt_line, stmt_col_zero, trimmed.to_owned()));
        }
        cur.clear();
        *has_content = false;
    };

    while i < bytes.len() {
        let b = bytes[i];
        // Triple-quoted strings (`"""..."""` or `'''...'''`): collapse to `""` so
        // docstrings never trigger import/importlib checks.
        if (b == b'"' || b == b'\'') && bytes.get(i..i + 3) == Some(&[b, b, b]) {
            if !has_content {
                stmt_line = line;
                stmt_col_zero = col == 0;
                has_content = true;
            }
            cur.push_str("\"\"");
            i += 3;
            col += 3;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                        col = 0;
                    } else {
                        col += 2;
                    }
                    i += 2;
                    continue;
                }
                if bytes.get(i..i + 3) == Some(&[b, b, b]) {
                    i += 3;
                    col += 3;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 0;
                    i += 1;
                } else {
                    let ch = text[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                    col += 1;
                }
            }
            continue;
        }
        // Single/double-quoted string literal: preserve verbatim (handles `#` & brackets inside).
        if b == b'"' || b == b'\'' {
            if !has_content {
                stmt_line = line;
                stmt_col_zero = col == 0;
                has_content = true;
            }
            let q = b;
            cur.push(q as char);
            i += 1;
            col += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    cur.push('\\');
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                        col = 0;
                        i += 2;
                        continue;
                    }
                    let next = text[i + 1..].chars().next().unwrap();
                    cur.push(next);
                    i += 1 + next.len_utf8();
                    col += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    // Unterminated single-line string; stop string mode cleanly.
                    break;
                }
                let ch = text[i..].chars().next().unwrap();
                cur.push(ch);
                i += ch.len_utf8();
                col += 1;
                if ch as u32 == q as u32 {
                    break;
                }
            }
            continue;
        }
        // Comment to end of line.
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Explicit line continuation `\` + newline.
        if b == b'\\'
            && (bytes.get(i + 1) == Some(&b'\n') || bytes.get(i + 1..i + 3) == Some(b"\r\n"))
        {
            i += if bytes.get(i + 1) == Some(&b'\r') {
                3
            } else {
                2
            };
            line += 1;
            col = 0;
            cur.push(' ');
            continue;
        }
        if b == b'\n' {
            if depth == 0 {
                flush(
                    &mut out,
                    &mut cur,
                    stmt_line,
                    stmt_col_zero,
                    &mut has_content,
                );
            } else {
                cur.push(' ');
            }
            line += 1;
            col = 0;
            i += 1;
            continue;
        }
        if b == b'\r' {
            i += 1;
            continue;
        }
        if b == b';' && depth == 0 {
            flush(
                &mut out,
                &mut cur,
                stmt_line,
                stmt_col_zero,
                &mut has_content,
            );
            i += 1;
            col += 1;
            continue;
        }
        if matches!(b, b'(' | b'[' | b'{') {
            depth += 1;
        } else if matches!(b, b')' | b']' | b'}') {
            depth = depth.saturating_sub(1);
        }
        if !has_content && !matches!(b, b' ' | b'\t') {
            stmt_line = line;
            stmt_col_zero = col == 0;
            has_content = true;
        }
        let ch = text[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
        col += 1;
    }
    flush(
        &mut out,
        &mut cur,
        stmt_line,
        stmt_col_zero,
        &mut has_content,
    );
    out
}

/// pytest collects functions named test* at module level or in Test* classes.
fn pytest_node(definition: &Definition) -> Option<String> {
    let parts: Vec<&str> = name(definition).split("::").collect();
    let collected = match parts.as_slice() {
        [function] => function.starts_with("test"),
        [class, function] => class.starts_with("Test") && function.starts_with("test"),
        _ => false,
    };
    collected.then(|| parts.join("::"))
}

/// A JavaScript or TypeScript test file. Components hold no tests of their own.
fn collectable_js(file: &str) -> bool {
    matches!(
        justless_graph::map::language(file),
        Some("JavaScript" | "TypeScript" | "TSX")
    ) && is_test_file(file)
}

/// Whether the runner's full suite runs tests in `file`: pytest's
/// `python_files` and `testpaths`, Jest/Vitest/Bun/Node/Playwright/Deno test
/// files, Dart/Flutter `test/*_test.dart` files, RSpec spec files, Go test
/// files in packages `./...` matches.
fn collects(workspace: &Workspace, index: &Index, runner: &Runner, file: &str) -> bool {
    runner.contains(file)
        && match runner.kind {
            Kind::Pytest => runner.pytest_collects(file),
            Kind::Jest => collectable_js(file),
            Kind::Vitest | Kind::Playwright => is_dot_test_or_spec_file(file),
            Kind::Mocha => mocha_collects(index, runner, file),
            Kind::Bun => is_bun_test_file(file),
            Kind::NodeTest => is_node_test_file(file),
            Kind::DenoTest => is_deno_test_file(file),
            Kind::DartTest => is_dart_test_file(&runner.root, file),
            Kind::Rspec => file.ends_with("_spec.rb"),
            Kind::Minitest => is_minitest_file(&runner.root, file),
            Kind::Go => go_collects(index, runner, file),
            Kind::ZigTest => {
                runner.zig.as_ref().and_then(|z| z.target_file.as_deref()) == Some(file)
            }
            Kind::Dotnet
            | Kind::Maven
            | Kind::Gradle
            | Kind::Sbt
            | Kind::Phpunit
            | Kind::Mix
            | Kind::Swift => polyglot_collects(workspace, index, runner, file),
            Kind::Cargo | Kind::Nextest | Kind::Command => true,
            Kind::BazelTest | Kind::Ctest => false,
        }
}

/// Whether `go test ./...` in the runner root runs the tests in `file`. The
/// pattern skips directories and files whose names start with `.` or `_`,
/// `testdata` and `vendor` directories, and directories with a `go.mod` of
/// their own, which hold another module.
fn go_collects(index: &Index, runner: &Runner, file: &str) -> bool {
    if !file.ends_with("_test.go") || !runner.contains(file) {
        return false;
    }
    let mut parts: Vec<&str> = runner.relative(file).split('/').collect();
    let name = parts.pop().unwrap_or_default();
    if name.starts_with(['.', '_']) {
        return false;
    }
    let mut directory = runner.root.clone();
    for part in parts {
        if part.starts_with(['.', '_']) || part == "testdata" || part == "vendor" {
            return false;
        }
        if !directory.is_empty() {
            directory.push('/');
        }
        directory.push_str(part);
        if index.files.contains_key(&format!("{directory}/go.mod")) {
            return false;
        }
    }
    true
}

/// pytest (node IDs) and file-based runners (Jest/Vitest/Bun/Node/Playwright/Deno/Dart/RSpec):
/// one step naming what to run.
fn file_plan(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    python: bool,
    extra_files: &BTreeMap<String, Hit>,
) -> RunnerPlan {
    let definitions = &index.definitions;
    let mut plan = full_plan(runner, Vec::new());
    plan.mode = Mode::Subset;
    plan.steps.clear();
    let collectable = |file: &str| collects(workspace, index, runner, file);
    let (tests, files) = gather(index, runner, analysis);
    let mut units = BTreeMap::<String, Selected>::new();
    let mut whole_files = BTreeSet::new();
    let add_whole_file = |whole_files: &mut BTreeSet<String>,
                          units: &mut BTreeMap<String, Selected>,
                          file: &str,
                          confidence: &'static str,
                          why: String| {
        let relative = runner.relative(file).to_owned();
        whole_files.insert(relative.clone());
        units.entry(relative.clone()).or_insert(Selected {
            id: relative.clone(),
            target: relative,
            confidence,
            why,
        });
    };
    for (&id, hit) in &tests {
        let definition = &definitions[id];
        let file = &definition.location.file;
        if !collectable(file) {
            continue;
        }
        if python && let Some(node) = pytest_node(definition) {
            let relative = runner.relative(file).to_owned();
            let unit = format!("{relative}::{node}");
            units.entry(unit.clone()).or_insert(Selected {
                id: unit,
                target: relative,
                confidence: confidence(hit),
                why: hit.why.clone(),
            });
        } else {
            add_whole_file(
                &mut whole_files,
                &mut units,
                file,
                confidence(hit),
                hit.why.clone(),
            );
        }
    }
    for (file, hit) in files
        .iter()
        .map(|(file, hit)| (file.as_str(), *hit))
        .chain(extra_files.iter().map(|(file, hit)| (file.as_str(), hit)))
    {
        if collectable(file) {
            add_whole_file(
                &mut whole_files,
                &mut units,
                file,
                confidence(hit),
                hit.why.clone(),
            );
        }
    }
    type ConventionFinder = fn(&Index, &str, &str) -> Vec<String>;
    let convention: Option<(ConventionFinder, &str)> = match runner.kind {
        Kind::DartTest => Some((dart_convention_tests, "Dart")),
        Kind::DenoTest => Some((deno_convention_tests, "Deno")),
        Kind::Mocha => Some((mocha_convention_tests, "Mocha")),
        Kind::Minitest => Some((minitest_convention_tests, "Rails/Ruby")),
        _ => None,
    };
    if let Some((find_tests, label)) = convention {
        for (file, _) in &analysis.files {
            if !in_scope(runner, file) {
                continue;
            }
            for candidate in find_tests(index, &runner.root, file) {
                if collectable(&candidate) {
                    add_whole_file(
                        &mut whole_files,
                        &mut units,
                        &candidate,
                        "mention",
                        format!("matches changed {file} by {label} test convention"),
                    );
                }
            }
        }
    }
    if python {
        // The import net: test files that name a changed module's dotted path.
        let mut texts = Texts::new(workspace);
        let modules: Vec<(String, String)> = analysis
            .files
            .iter()
            .filter(|(file, _)| file.ends_with(".py") && runner.contains(file))
            .filter_map(|(file, _)| Some((file.clone(), dotted(runner.relative(file))?)))
            .collect();
        let candidates: Vec<String> = index
            .files
            .keys()
            .filter(|file| collectable(file))
            .cloned()
            .collect();
        for (file, module) in &modules {
            let (package, leaf) = module.rsplit_once('.').unwrap_or(("", module));
            for candidate in &candidates {
                if candidate == file {
                    continue;
                }
                let Some(text) = texts.get(candidate) else {
                    continue;
                };
                let from_import = !package.is_empty()
                    && text.lines().any(|line| {
                        let line = line.trim();
                        line.starts_with(&format!("from {package} import")) && has_word(line, leaf)
                    });
                if text.contains(module.as_str()) || from_import {
                    add_whole_file(
                        &mut whole_files,
                        &mut units,
                        candidate,
                        "mention",
                        format!("imports {module}, which changed in {file}"),
                    );
                }
            }
        }
        // A nested conftest.py applies to the test files under its directory.
        for (file, _) in &analysis.files {
            if file_name(file) == "conftest.py" && runner.contains(file) {
                let directory = file_dir(file);
                for candidate in &candidates {
                    if under(candidate, directory) {
                        add_whole_file(
                            &mut whole_files,
                            &mut units,
                            candidate,
                            "scope",
                            format!("{file} provides its fixtures"),
                        );
                    }
                }
            }
        }
    }
    // A whole file covers its node IDs.
    units.retain(|unit, _| {
        !python
            || !unit.contains("::")
            || !whole_files.contains(unit.split("::").next().unwrap_or(unit))
    });
    let indexed = if python {
        definitions
            .iter()
            .filter(|d| d.test && collectable(&d.location.file) && pytest_node(d).is_some())
            .count()
    } else {
        index.files.keys().filter(|file| collectable(file)).count()
    };
    let mut count = 0;
    if python {
        for definition in definitions
            .iter()
            .filter(|d| d.test && collectable(&d.location.file))
        {
            let Some(node) = pytest_node(definition) else {
                continue;
            };
            let relative = runner.relative(&definition.location.file);
            if whole_files.contains(relative) || units.contains_key(&format!("{relative}::{node}"))
            {
                count += 1;
            }
        }
    } else {
        count = whole_files.len();
    }
    let mut ids: Vec<String> = units.keys().cloned().collect();
    if ids.len() > MAX_NAMES || argv_bytes(&ids) > MAX_ARGV_BYTES {
        ids = ids
            .iter()
            .map(|id| id.split("::").next().unwrap_or(id).to_owned())
            .collect();
        ids.dedup();
    }
    match runner.kind {
        // Jest and Playwright read each argument as a regular expression; a
        // path with a syntax character other than `.` is escaped.
        // A `.` matches itself among other characters, so only a path with
        // another syntax character needs escaping to match itself.
        Kind::Jest | Kind::Playwright
            if !runner.base.iter().any(|word| word == "--runTestsByPath") =>
        {
            for id in &mut ids {
                if id.contains(|c: char| "^$\\*+?()[]{}|".contains(c)) {
                    *id = regex_escaped(id);
                }
            }
        }
        // `node --test` and Mocha expand glob patterns in positional file args.
        Kind::NodeTest | Kind::Mocha => {
            if let Some(id) = ids.iter().find(|id| id.contains(GLOB_CHARS)) {
                let label = runner.kind.label();
                return full_plan(
                    runner,
                    vec![Reason::new(
                        "glob-path",
                        format!("{id} holds glob characters, which {label} would expand"),
                    )],
                );
            }
        }
        Kind::Pytest => {
            for id in &mut ids {
                let file_part = units.get(id).map_or(id.as_str(), |s| s.target.as_str());
                if file_part.contains("::") {
                    return full_plan(
                        runner,
                        vec![Reason::new(
                            "ambiguous-filter",
                            format!(
                                "{file_part} contains '::', which pytest reads as a node-ID separator"
                            ),
                        )],
                    );
                }
                if file_part.contains(['[', ']']) {
                    return full_plan(
                        runner,
                        vec![Reason::new(
                            "ambiguous-filter",
                            format!(
                                "{file_part} contains '[' or ']', which pytest reads as parametrization brackets"
                            ),
                        )],
                    );
                }
                if id.starts_with('-') {
                    *id = format!("./{id}");
                }
            }
        }
        Kind::Phpunit | Kind::Mix => {
            for id in &mut ids {
                if id.starts_with('-') {
                    *id = format!("./{id}");
                }
            }
        }
        _ => {}
    }
    if !ids.is_empty() && runner.kind == Kind::Minitest && runner.minitest_rake {
        // `rake test TEST=<file>` preserves prerequisite tasks without rewriting
        // `rake` into `ruby`, but only safely addresses a single file.
        if ids.len() == 1 {
            let mut argv = runner.base.clone();
            argv.push(format!("TEST={}", ids[0]));
            plan.steps.push(Step::new(StepKind::Filtered, argv));
        } else {
            let mut full = full_plan(
                runner,
                vec![Reason::new(
                    "runner-limit",
                    format!(
                        "rake test TEST= only selects a single file ({} test files affected); running the full suite",
                        ids.len()
                    ),
                )],
            );
            full.indexed = indexed;
            full.selected = count;
            full.tests = units.into_values().collect();
            return full;
        }
    } else if !ids.is_empty() && runner.kind == Kind::Phpunit {
        // PHPUnit before 10 reads a second path as the file of a class named
        // by the first, so each file runs in a step of its own.
        for id in &ids {
            let mut argv = runner.base.clone();
            argv.push(id.clone());
            plan.steps.push(Step::new(StepKind::Filtered, argv));
        }
    } else if !ids.is_empty() {
        let mut argv = runner.base.clone();
        if runner.kind == Kind::DenoTest
            && let Some(sep) = argv.iter().position(|word| word == "--")
        {
            // Insert selected test files before `--` so trailing script args
            // remain forwarded to `Deno.args`.
            argv.splice(sep..sep, ids.iter().cloned());
        } else {
            if runner.kind == Kind::Mocha
                && !argv.iter().any(|word| word == "--")
                && (has_mocha_array_opt(&argv) || ids.iter().any(|id| id.starts_with('-')))
            {
                // Separate file arguments from Mocha's array-valued options (`-r`,
                // `--require`, `--extension`) so yargs never swallows test files.
                argv.push("--".into());
            }
            argv.extend(ids.iter().cloned());
        }
        plan.steps.push(Step::new(StepKind::Filtered, argv));
    } else {
        plan.mode = Mode::Nothing;
    }
    plan.indexed = indexed;
    plan.selected = count;
    plan.tests = units.into_values().collect();
    plan
}

/// The plural of a unit of selection: `test files`, `test classes`.
pub fn plural_noun(noun: &str) -> String {
    if noun.ends_with('s') {
        format!("{noun}es")
    } else {
        format!("{noun}s")
    }
}

/// Maven, Gradle, `dotnet test` and `swift test`: one step that selects the
/// test classes of every test file reached, by the filter the runner takes.
/// A class name Justless cannot write as a filter that matches exactly that
/// class, or a filter too long to pass, runs the full suite instead.
fn class_plan(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
) -> Result<RunnerPlan, Reason> {
    let definitions = &index.definitions;
    let mut plan = full_plan(runner, Vec::new());
    plan.mode = Mode::Subset;
    plan.steps.clear();
    let (tests, files) = gather(index, runner, analysis);
    // A reached test the runner cannot select by class, such as a Swift
    // `@Test` function outside any type, would be left out of the subset.
    for file in tests
        .keys()
        .map(|&id| &definitions[id].location.file)
        .chain(files.keys())
    {
        if in_scope_language(runner, file)
            && in_test_tree(runner, file)
            && let Err(why) = test_classes(workspace, index, runner, file)
        {
            return Err(Reason::new("ambiguous-filter", why));
        }
    }
    // The strongest evidence for each test file reached.
    let mut chosen = BTreeMap::<String, &Hit>::new();
    for (&id, hit) in &tests {
        let file = &definitions[id].location.file;
        if collects(workspace, index, runner, file) {
            insert_better_hit_ref(&mut chosen, file.clone(), hit);
        }
    }
    for (file, hit) in &files {
        if collects(workspace, index, runner, file) {
            insert_better_hit_ref(&mut chosen, file.clone(), hit);
        }
    }
    // Every test class the suite runs, by its simple name.
    let mut holders = BTreeSet::new();
    let mut indexed = 0;
    for file in index.files.keys() {
        if collects(workspace, index, runner, file) {
            let classes = test_classes(workspace, index, runner, file).unwrap_or_default();
            indexed += classes.len();
            holders.extend(classes);
        }
    }
    // Gradle's JUnit Platform, the .NET frameworks, XCTest, and sbt also run
    // classes whose tests are inherited or discovered by framework supertype,
    // whatever their name. Code in the test tree that runs no test Justless
    // can select by class must fall back conservatively rather than drop tests.
    if matches!(
        runner.kind,
        Kind::Gradle | Kind::Dotnet | Kind::Swift | Kind::Sbt
    ) {
        for file in files
            .keys()
            .chain(tests.keys().map(|&id| &definitions[id].location.file))
        {
            if !index.files.contains_key(file)
                || !in_scope_language(runner, file)
                || !in_test_tree(runner, file)
                || collects(workspace, index, runner, file)
            {
                continue;
            }
            let text = justless_core::text::read_regular_to_string(&workspace.root.join(file))
                .unwrap_or_default();
            if runner.kind == Kind::Sbt && has_concrete_scala_or_java_type(&text) {
                return Err(Reason::new(
                    "ambiguous-filter",
                    format!(
                        "{file} declares a concrete type under src/test/ that sbt may run as a test suite without a recognized test class name or supertype"
                    ),
                ));
            }
            if let Some(class) = holders.iter().find(|class| {
                text.lines()
                    .any(|line| justless_graph::impact::has_word(line, class))
            }) {
                return Err(Reason::new(
                    "ambiguous-filter",
                    format!(
                        "{file} names the test class {class} and runs no test Justless can select by class, so it may inherit tests"
                    ),
                ));
            }
        }
    }
    let mut units = BTreeMap::<String, Selected>::new();
    for (file, hit) in &chosen {
        let classes = test_classes(workspace, index, runner, file)
            .map_err(|why| Reason::new("ambiguous-filter", why))?;
        let text = justless_core::text::read_regular_to_string(&workspace.root.join(file))
            .unwrap_or_default();
        let bases = abstract_types(&text);
        // Classes whose nested classes hold tests a class filter may drop.
        let nested = match (runner.kind, &runner.discovery.nested) {
            (Kind::Maven, Some(why)) => Some(why.clone()),
            (Kind::Swift, _) => Some(
                "XCTest may name a nested test class apart from the class that holds it".to_owned(),
            ),
            _ => None,
        };
        if let Some(why) = nested
            && let Some(class) = nested_test_holders(index, file).into_iter().next()
        {
            return Err(Reason::new(
                "ambiguous-filter",
                format!("{file}: {class} holds nested test classes, and {why}"),
            ));
        }
        for class in classes {
            if bases.contains(&class) {
                continue;
            }
            let Some(unit) = class_filter_name(runner, file, &text, &class) else {
                return Err(Reason::new(
                    "ambiguous-filter",
                    format!(
                        "{file}: Justless cannot write {class} as a {} filter that selects only it",
                        runner.kind.label()
                    ),
                ));
            };
            units.entry(unit.clone()).or_insert(Selected {
                id: unit,
                target: runner.relative(file).to_owned(),
                confidence: confidence(hit),
                why: hit.why.clone(),
            });
        }
    }
    let names: Vec<String> = units.keys().cloned().collect();
    plan.indexed = indexed;
    plan.selected = names.len();
    plan.tests = units.into_values().collect();
    if names.is_empty() {
        plan.mode = Mode::Nothing;
        return Ok(plan);
    }
    let argv = class_argv(runner, &names);
    if names.len() > MAX_NAMES || argv_bytes(&argv) > MAX_ARGV_BYTES {
        return Err(Reason::new(
            "long-filter",
            format!(
                "{} selected test classes make a filter too long to pass to {}",
                names.len(),
                runner.kind.label()
            ),
        ));
    }
    let mut step = Step::new(StepKind::Filtered, argv);
    step.names.insert("*".into(), names);
    plan.steps.push(step);
    Ok(plan)
}

/// The name a runner's filter selects a test class by: Java and Kotlin's
/// fully qualified class name, C#'s namespace and class, or SwiftPM's
/// `Target.Type`. `None` when the text does not settle it, such as a C# file
/// with several namespaces, or the name holds characters a filter reads
/// otherwise.
fn class_filter_name(runner: &Runner, file: &str, text: &str, class: &str) -> Option<String> {
    let identifier = |name: &str| {
        !name.is_empty()
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if !identifier(class) {
        return None;
    }
    let path_ok = |path: &str| path.split('.').all(identifier);
    let prefixed = |scope: Option<String>| match scope {
        Some(scope) if !scope.is_empty() => path_ok(&scope).then(|| format!("{scope}.{class}")),
        _ => Some(class.to_owned()),
    };
    match runner.kind {
        Kind::Maven | Kind::Gradle => {
            let package = text.lines().find_map(|line| {
                let rest = line.trim().strip_prefix("package ")?;
                Some(rest.trim().trim_end_matches(';').trim().to_owned())
            });
            prefixed(package)
        }
        Kind::Sbt => {
            let mut parts = Vec::<String>::new();
            for raw in text.lines() {
                let line = raw.split("//").next().unwrap_or(raw).trim();
                let Some(rest) = line.strip_prefix("package ") else {
                    continue;
                };
                let rest = rest.trim();
                if rest.starts_with("object ") || rest.contains('{') {
                    return None;
                }
                let seg = rest.trim_end_matches(';').trim();
                if !seg.is_empty() {
                    parts.push(seg.to_owned());
                }
            }
            let package = (!parts.is_empty()).then(|| parts.join("."));
            prefixed(package)
        }
        Kind::Dotnet => {
            let namespaces: Vec<String> = text
                .lines()
                .filter_map(|line| {
                    let rest = line.trim().strip_prefix("namespace ")?;
                    Some(
                        rest.split(|c: char| c == ';' || c == '{' || c.is_whitespace())
                            .next()
                            .unwrap_or("")
                            .to_owned(),
                    )
                })
                .collect();
            match namespaces.as_slice() {
                [] => Some(class.to_owned()),
                [one] => prefixed(Some(one.clone())),
                _ => None,
            }
        }
        Kind::Swift => {
            let relative = runner.relative(file);
            let target = relative.strip_prefix("Tests/")?.split('/').next()?;
            // The file must sit in a target directory, not in `Tests` itself.
            (relative.matches('/').count() >= 2 && identifier(target))
                .then(|| format!("{target}.{class}"))
        }
        _ => None,
    }
}

/// The base command with a filter that runs exactly the named classes:
/// Surefire's `-Dtest`, Gradle's `--tests` after the `test` task, VSTest's
/// `--filter` with `FullyQualifiedName~`, or SwiftPM's `--filter` regular
/// expression, which `/` ends at the class.
fn class_argv(runner: &Runner, names: &[String]) -> Vec<String> {
    let mut argv = runner.base.clone();
    match runner.kind {
        Kind::Maven => argv.push(format!("-Dtest={}", names.join(","))),
        Kind::Gradle => {
            let at = crate::runners::gradle_test_task_index(&argv).map_or(argv.len(), |at| at + 1);
            let filters = names
                .iter()
                .flat_map(|name| ["--tests".to_owned(), name.clone()]);
            argv.splice(at..at, filters);
        }
        Kind::Sbt => {
            let cmd = format!("testOnly {}", names.join(" "));
            if let Some(at) = crate::runners::sbt_test_task_index(&argv) {
                argv[at] = cmd;
            } else {
                argv.push(cmd);
            }
        }
        Kind::Dotnet => {
            argv.push("--filter".into());
            argv.push(
                names
                    .iter()
                    .map(|name| format!("FullyQualifiedName~{name}"))
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
        Kind::Swift => {
            argv.push("--filter".into());
            argv.push(
                names
                    .iter()
                    .map(|name| format!("{}/", regex_escaped(name)))
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
        _ => {}
    }
    argv
}

/// Characters a glob pattern gives meaning to.
const GLOB_CHARS: &[char] = &['*', '?', '[', ']', '{', '}', '(', ')', '!', '\\'];

/// `text` as a regular expression that matches it literally. Only syntax
/// characters are escaped, which JavaScript accepts with or without the `u` flag.
fn regex_escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "^$\\.*+?()[]{}|".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// What `go test` runs: tests, examples and fuzz seeds in `_test.go` files. An
/// example or fuzz target has no `*testing.T` and runs with its whole package.
fn go_test_like(definition: &Definition) -> bool {
    definition.location.file.ends_with("_test.go")
        && ["Test", "Example", "Fuzz"]
            .iter()
            .any(|prefix| short(definition).starts_with(prefix))
}

fn is_go_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .enumerate()
            .all(|(i, c)| c == '_' || c.is_alphabetic() || (i > 0 && c.is_numeric()))
}

/// Whether `definition` is a top-level `func TestX(t *testing.T)` that
/// `go test -run` can select directly, including multi-line signatures.
fn is_go_top_level_test(texts: &mut Texts, definition: &Definition) -> bool {
    let fn_name = name(definition);
    if definition.kind != "function"
        || fn_name.contains("::")
        || !fn_name.starts_with("Test")
        || fn_name
            .strip_prefix("Test")
            .and_then(|rest| rest.chars().next())
            .is_some_and(char::is_lowercase)
    {
        return false;
    }
    let start_line = definition.declaration.max(1);
    let max_line = definition.location.end.min(start_line.saturating_add(16));
    let mut header = String::new();
    let mut param_buf = String::new();
    let mut in_block_comment = false;
    let mut found_open = false;
    let mut closed = false;
    let mut depth = 0usize;

    for line_no in start_line..=max_line {
        let Some(raw) = texts.line(&definition.location.file, line_no) else {
            break;
        };
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_block_comment {
                if bytes.get(i..i + 2) == Some(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if bytes.get(i..i + 2) == Some(b"//") {
                break;
            }
            if bytes.get(i..i + 2) == Some(b"/*") {
                in_block_comment = true;
                i += 2;
                continue;
            }
            let ch = raw[i..].chars().next().unwrap();
            i += ch.len_utf8();
            if !found_open {
                if ch == '(' {
                    // Reject methods (`func (r T)`) and generic functions (`func TestX[T](...)`).
                    let prefix = header.trim();
                    if !prefix.starts_with("func") || prefix.contains('[') {
                        return false;
                    }
                    let after_func = prefix["func".len()..].trim();
                    if after_func != fn_name {
                        return false;
                    }
                    found_open = true;
                    depth = 1;
                } else if ch == '{' {
                    return false;
                } else {
                    header.push(ch);
                }
            } else if !closed {
                match ch {
                    '(' => {
                        depth += 1;
                        param_buf.push(ch);
                    }
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            closed = true;
                        } else {
                            param_buf.push(ch);
                        }
                    }
                    '{' => return false,
                    _ => param_buf.push(ch),
                }
            } else {
                // After closing `)`, require no return type before `{`.
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '{' {
                    break;
                }
                return false;
            }
        }
        if closed {
            break;
        }
        if !found_open {
            header.push(' ');
        } else {
            param_buf.push(' ');
        }
    }
    if !closed {
        return false;
    }
    let param = param_buf.trim().trim_end_matches(',').trim();
    if param.is_empty() || param.contains(',') {
        return false;
    }
    let Some(before_type) = param.strip_suffix("testing.T") else {
        return false;
    };
    let Some(before_star) = before_type.trim_end().strip_suffix('*') else {
        return false;
    };
    let param_name = before_star.trim();
    param_name.is_empty() || is_go_ident(param_name)
}

/// Go's command for some packages: the base command with `./...` replaced,
/// and `-v` so the tests that ran are named and can be checked.
pub fn go_argv(base: &[String], packages: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = base
        .iter()
        .filter(|word| *word != "./...")
        .cloned()
        .collect();
    let named = argv
        .iter()
        .any(|word| word == "-json" || word == "-v" || word.starts_with("-v="));
    if !named && let Some(at) = argv.iter().position(|word| word == "test") {
        argv.insert(at + 1, "-v".into());
    }
    argv.extend(packages.iter().cloned());
    argv
}

/// Builds a `go test -run` regular expression matching `names`.
/// Go splits `-run` on unbracketed `/` into per-level subtest regexes, so a
/// single subtest path anchors and regex-escapes each `/`-separated level, while
/// multiple names anchor their top-level test prefixes cleanly.
pub(crate) fn go_run_pattern(names: &[String]) -> String {
    if names.len() == 1 && names[0].contains('/') {
        return names[0]
            .split('/')
            .map(|seg| format!("^{}$", regex_escaped(seg)))
            .collect::<Vec<_>>()
            .join("/");
    }
    let tops: BTreeSet<String> = names
        .iter()
        .map(|name| regex_escaped(name.split('/').next().unwrap_or(name)))
        .collect();
    format!("^({})$", tops.into_iter().collect::<Vec<_>>().join("|"))
}

/// Go: `go test -v PACKAGES -run '^(TestA|TestB)$'` for top-level tests, and
/// whole packages for tests `-run` cannot name, such as suite methods.
fn go_plan(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
) -> RunnerPlan {
    let definitions = &index.definitions;
    let mut plan = full_plan(runner, Vec::new());
    plan.mode = Mode::Subset;
    plan.steps.clear();
    let mut texts = Texts::new(workspace);
    let (tests, files) = gather(index, runner, analysis);
    // Package → names for `-run`, and packages that run whole.
    let mut named = BTreeMap::<String, BTreeSet<String>>::new();
    let mut whole = BTreeSet::<String>::new();
    let mut selected = Vec::new();
    let test_like = |definition: &Definition| {
        go_test_like(definition) && go_collects(index, runner, &definition.location.file)
    };
    // `-run` matches only top-level `func TestX(t *testing.T)`; a suite method
    // such as `func (s *CartSuite) TestCount()` runs as a subtest of another.
    let top_level =
        |texts: &mut Texts, definition: &Definition| is_go_top_level_test(texts, definition);
    let package_of = |file: &str| -> String {
        match runner.relative(file).rsplit_once('/') {
            Some((directory, _)) => format!("./{directory}"),
            None => ".".into(),
        }
    };
    let mut choose = |definition: &Definition, hit: &Hit, texts: &mut Texts| {
        let package = package_of(&definition.location.file);
        if top_level(texts, definition) {
            named
                .entry(package.clone())
                .or_default()
                .insert(name(definition).to_owned());
        } else {
            whole.insert(package.clone());
        }
        selected.push(Selected {
            id: short(definition).to_owned(),
            target: package,
            confidence: confidence(hit),
            why: hit.why.clone(),
        });
    };
    for (&id, hit) in &tests {
        if test_like(&definitions[id]) {
            choose(&definitions[id], hit, &mut texts);
        }
    }
    for (file, hit) in &files {
        if go_collects(index, runner, file) {
            for definition in definitions
                .iter()
                .filter(|d| &d.location.file == file && test_like(d))
            {
                choose(definition, hit, &mut texts);
            }
        }
    }
    named.retain(|package, _| !whole.contains(package));
    plan.indexed = definitions.iter().filter(|d| test_like(d)).count();
    plan.selected = definitions
        .iter()
        .filter(|d| {
            test_like(d) && {
                let package = package_of(&d.location.file);
                whole.contains(&package)
                    || named
                        .get(&package)
                        .is_some_and(|names| names.contains(name(d)))
            }
        })
        .count();
    if !named.is_empty() {
        let packages: Vec<String> = named.keys().cloned().collect();
        let list: Vec<String> = named
            .values()
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut argv = go_argv(&runner.base, &packages);
        argv.push("-run".into());
        argv.push(go_run_pattern(&list));
        if list.len() > MAX_NAMES || argv_bytes(&argv) > MAX_ARGV_BYTES {
            whole.extend(packages);
            named.clear();
        } else {
            let mut step = Step::new(StepKind::Filtered, argv);
            step.widen = packages
                .iter()
                .map(|package| (package.clone(), vec![package.clone()]))
                .collect();
            step.names = named
                .into_iter()
                .map(|(package, names)| (package, names.into_iter().collect()))
                .collect();
            plan.steps.push(step);
        }
    }
    if !whole.is_empty() {
        let packages: Vec<String> = whole.into_iter().collect();
        plan.steps.push(Step::new(
            StepKind::Unfiltered,
            go_argv(&runner.base, &packages),
        ));
    }
    if plan.steps.is_empty() {
        plan.mode = Mode::Nothing;
    }
    selected.sort_by(|a, b| (&a.target, &a.id).cmp(&(&b.target, &b.id)));
    selected.dedup_by(|a, b| a.target == b.target && a.id == b.id);
    plan.tests = selected;
    plan
}

/// Maps a changed JS/TS source file under `root` to existing Mocha convention
/// test files (`test/<stem>.{test,spec}.<ext>`, `test/<stem>.<ext>`, `tests/`,
/// `spec/`, and colocated `*.{test,spec}.<ext>`). `file_plan` filters every
/// candidate through `mocha_collects` so only files the base command runs stay.
fn mocha_convention_tests(index: &Index, root: &str, file: &str) -> Vec<String> {
    if !under(file, root) || is_dot_test_or_spec_file(file) {
        return Vec::new();
    }
    let relative = if root.is_empty() {
        file
    } else {
        match file.strip_prefix(root).and_then(|s| s.strip_prefix('/')) {
            Some(rel) => rel,
            None => return Vec::new(),
        }
    };
    const EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
    let Some((stem_path, ext)) = EXTS.iter().find_map(|ext| {
        relative
            .strip_suffix(&format!(".{ext}"))
            .map(|stem| (stem, *ext))
    }) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    let mut push_if_exists = |candidate: String| {
        if candidate != file
            && index.files.contains_key(&candidate)
            && !matches.contains(&candidate)
        {
            matches.push(candidate);
        }
    };
    let mut try_stem = |base_stem: &str, allow_plain: bool| {
        for cand_ext in std::iter::once(ext).chain(EXTS.iter().copied()) {
            for suffix in [".test", ".spec"] {
                push_if_exists(join_rel(root, &format!("{base_stem}{suffix}.{cand_ext}")));
            }
            if allow_plain {
                push_if_exists(join_rel(root, &format!("{base_stem}.{cand_ext}")));
            }
        }
    };
    try_stem(stem_path, false);
    let inner = stem_path
        .strip_prefix("src/")
        .or_else(|| stem_path.strip_prefix("lib/"))
        .unwrap_or(stem_path);
    try_stem(&format!("test/{inner}"), true);
    try_stem(&format!("tests/{inner}"), false);
    try_stem(&format!("spec/{inner}"), false);
    matches
}

/// Maps a changed Ruby/Rails source file under `root` to existing Minitest
/// convention test files:
/// - `app/models/order.rb` -> `test/models/order_test.rb`
/// - `app/controllers/orders_controller.rb` -> `test/controllers/orders_controller_test.rb`
/// - `lib/foo/bar.rb` -> `test/foo/bar_test.rb`, `test/lib/foo/bar_test.rb`
fn minitest_convention_tests(index: &Index, root: &str, file: &str) -> Vec<String> {
    if !under(file, root) || is_minitest_file(root, file) {
        return Vec::new();
    }
    let relative = if root.is_empty() {
        file
    } else {
        match file.strip_prefix(root).and_then(|s| s.strip_prefix('/')) {
            Some(rel) => rel,
            None => return Vec::new(),
        }
    };
    let Some(stem) = relative.strip_suffix(".rb") else {
        return Vec::new();
    };
    if relative.starts_with("test/") {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    if let Some(inner) = stem.strip_prefix("app/") {
        candidates.push(join_rel(root, &format!("test/{inner}_test.rb")));
    } else if let Some(inner) = stem.strip_prefix("lib/") {
        candidates.push(join_rel(root, &format!("test/{inner}_test.rb")));
        candidates.push(join_rel(root, &format!("test/lib/{inner}_test.rb")));
    } else {
        candidates.push(join_rel(root, &format!("test/{stem}_test.rb")));
    }
    let mut matches = Vec::new();
    for candidate in candidates {
        if index.files.contains_key(&candidate)
            && is_minitest_file(root, &candidate)
            && !matches.contains(&candidate)
        {
            matches.push(candidate);
        }
    }
    matches
}

/// Transitive dependency graph for Ruby Minitest / Rails test suites: combines
/// explicit `require_relative`/`require` edges, Rails autoloaded class/module
/// constant references, and controller URL/path helper mentions.
struct MinitestGraph {
    /// `target_rb_file -> [(dependent_rb_file, why)]`
    edges: BTreeMap<String, Vec<(String, String)>>,
}

impl MinitestGraph {
    fn build(
        workspace: &Workspace,
        index: &Index,
        runner: &Runner,
        ruby_graph: Option<&RubyGraph>,
    ) -> Self {
        let mut edges = BTreeMap::<String, Vec<(String, String)>>::new();
        if let Some(rg) = ruby_graph {
            for (target, list) in &rg.requires {
                if !runner.contains(target) {
                    continue;
                }
                for edge in list {
                    if runner.contains(&edge.from) && edge.from != *target {
                        edges.entry(target.clone()).or_default().push((
                            edge.from.clone(),
                            format!("{} at {}:{} → {target}", edge.kind, edge.from, edge.line),
                        ));
                    }
                }
            }
        }
        let rb_files: Vec<String> = index
            .files
            .keys()
            .filter(|f| f.ends_with(".rb") && runner.contains(f))
            .cloned()
            .collect();
        let mut texts = Texts::new(workspace);
        // Map declared Ruby class/module names in non-test files to their defining files.
        let mut const_owners = BTreeMap::<String, BTreeSet<String>>::new();
        for def in &index.definitions {
            if !def.location.file.ends_with(".rb")
                || !runner.contains(&def.location.file)
                || is_minitest_file(&runner.root, &def.location.file)
                || !matches!(def.kind.as_str(), "class" | "module")
            {
                continue;
            }
            let sym = short(def);
            if sym.len() >= 3 && !UBIQUITOUS.contains(&sym) {
                const_owners
                    .entry(sym.to_owned())
                    .or_default()
                    .insert(def.location.file.clone());
            }
        }
        for (sym, owners) in &const_owners {
            let fp = Fingerprint::new(sym);
            for file in &rb_files {
                if owners.contains(file)
                    || !index
                        .fingerprints
                        .get(file)
                        .is_some_and(|candidate| candidate.includes(fp))
                {
                    continue;
                }
                let Some(text) = texts.get(file) else {
                    continue;
                };
                if !text.contains(sym.as_str()) {
                    continue;
                }
                if let Some((idx, _)) = text
                    .lines()
                    .enumerate()
                    .find(|(_, line)| !comment_only(line) && has_word(line, sym))
                {
                    let line_no = idx + 1;
                    for owner in owners {
                        edges.entry(owner.clone()).or_default().push((
                            file.clone(),
                            format!("references {sym} at {file}:{line_no} → {owner}"),
                        ));
                    }
                }
            }
        }
        // Controller route-helper links: `app/controllers/.../orders_controller.rb`
        // -> Minitest files referencing `orders_url`, `orders_path`, `order_url`, `order_path`.
        let mt_test_files: Vec<&String> = rb_files
            .iter()
            .filter(|f| is_minitest_file(&runner.root, f))
            .collect();
        for file in &rb_files {
            let rel = runner.relative(file);
            let Some(rest) = rel.strip_prefix("app/controllers/") else {
                continue;
            };
            let Some(stem) = file_name(rest).strip_suffix("_controller.rb") else {
                continue;
            };
            if stem.len() < 3 {
                continue;
            }
            let mut helpers = vec![format!("{stem}_url"), format!("{stem}_path")];
            if let Some(singular) = stem.strip_suffix('s')
                && singular.len() >= 3
            {
                helpers.push(format!("{singular}_url"));
                helpers.push(format!("{singular}_path"));
            }
            for test_file in &mt_test_files {
                let Some(text) = texts.get(test_file) else {
                    continue;
                };
                if let Some(helper) = helpers.iter().find(|h| text.contains(h.as_str()))
                    && let Some((idx, _)) = text
                        .lines()
                        .enumerate()
                        .find(|(_, line)| !comment_only(line) && has_word(line, helper))
                {
                    edges.entry(file.clone()).or_default().push((
                        (*test_file).clone(),
                        format!(
                            "uses route helper {helper} at {test_file}:{} → {file}",
                            idx + 1
                        ),
                    ));
                }
            }
        }
        Self { edges }
    }

    fn reach(&self, index: &Index, runner: &Runner, starts: &[String]) -> BTreeMap<String, String> {
        let mut test_files = BTreeMap::<String, String>::new();
        let mut visited = HashSet::<String>::new();
        let mut queue = VecDeque::<(String, String)>::new();
        for start in starts {
            if visited.insert(start.clone()) {
                queue.push_back((start.clone(), String::new()));
            }
        }
        while let Some((current, prefix_why)) = queue.pop_front() {
            for candidate in minitest_convention_tests(index, &runner.root, &current) {
                let why = if prefix_why.is_empty() {
                    format!("matches {current} by Rails/Ruby test convention")
                } else {
                    format!("matches {current} by Rails/Ruby test convention · {prefix_why}")
                };
                test_files.entry(candidate).or_insert(why);
            }
            for (next, edge_why) in self.edges.get(&current).into_iter().flatten() {
                let why = if prefix_why.is_empty() {
                    edge_why.clone()
                } else {
                    format!("{edge_why} · {prefix_why}")
                };
                if is_minitest_file(&runner.root, next) {
                    test_files.entry(next.clone()).or_insert(why);
                } else if visited.insert(next.clone()) {
                    queue.push_back((next.clone(), why));
                }
            }
        }
        test_files
    }
}

/// Static lexical scan of a single `.zig` file for soundness guards.
#[derive(Default)]
struct ZigScan {
    external_imports: Vec<String>,
    dynamic_markers: Vec<&'static str>,
    has_anonymous_test: bool,
    named_test_count: usize,
    has_complex_test_name: bool,
}

fn skip_zig_ws_and_comments(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        if bytes[*i].is_ascii_whitespace() {
            *i += 1;
        } else if bytes.get(*i..*i + 2) == Some(b"//") {
            *i += 2;
            while *i < bytes.len() && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else {
            break;
        }
    }
}

/// Reads a Zig double-quoted string literal starting at `bytes[*i] == b'"'`.
/// Returns `(raw_body, had_escape)` and advances `*i` past the closing `"`.
fn read_zig_string(src: &str, bytes: &[u8], i: &mut usize) -> Option<(String, bool)> {
    if bytes.get(*i) != Some(&b'"') {
        return None;
    }
    *i += 1;
    let start = *i;
    let mut escaped = false;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                escaped = true;
                *i = (*i + 2).min(bytes.len());
            }
            b'"' => {
                let body = src[start..*i].to_owned();
                *i += 1;
                return Some((body, escaped));
            }
            b'\n' => return None,
            _ => *i += 1,
        }
    }
    None
}

fn scan_zig_source(src: &str) -> ZigScan {
    let mut scan = ZigScan::default();
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Line/doc comment `//...`
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Multiline string `\\...`
        if b == b'\\' && bytes.get(i + 1) == Some(&b'\\') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // String literal `"..."`
        if b == b'"' {
            if read_zig_string(src, bytes, &mut i).is_none() {
                i += 1;
            }
            continue;
        }
        // Character literal `'...'`
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else if bytes[i] == b'\n' {
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Builtin `@name` or quoted identifier `@"..."`
        if b == b'@' {
            if bytes.get(i + 1) == Some(&b'"') {
                i += 1;
                let _ = read_zig_string(src, bytes, &mut i);
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            let builtin = &src[start..end];
            i = end;
            match builtin {
                "cImport" => {
                    if !scan.dynamic_markers.contains(&"@cImport") {
                        scan.dynamic_markers.push("@cImport");
                    }
                }
                "embedFile" => {
                    if !scan.dynamic_markers.contains(&"@embedFile") {
                        scan.dynamic_markers.push("@embedFile");
                    }
                }
                "import" => {
                    let mut k = i;
                    skip_zig_ws_and_comments(bytes, &mut k);
                    if bytes.get(k) == Some(&b'(') {
                        k += 1;
                        skip_zig_ws_and_comments(bytes, &mut k);
                        if let Some((arg, escaped)) = read_zig_string(src, bytes, &mut k) {
                            skip_zig_ws_and_comments(bytes, &mut k);
                            if !escaped && bytes.get(k) == Some(&b')') {
                                if arg != "std" && arg != "builtin" {
                                    scan.external_imports.push(arg);
                                }
                                i = k + 1;
                            } else {
                                scan.external_imports.push("<dynamic>".into());
                            }
                        } else {
                            scan.external_imports.push("<dynamic>".into());
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            match word {
                "refAllDecls" => {
                    if !scan.dynamic_markers.contains(&"refAllDecls") {
                        scan.dynamic_markers.push("refAllDecls");
                    }
                }
                "refAllDeclsRecursive" => {
                    if !scan.dynamic_markers.contains(&"refAllDeclsRecursive") {
                        scan.dynamic_markers.push("refAllDeclsRecursive");
                    }
                }
                "usingnamespace" => {
                    if !scan.dynamic_markers.contains(&"usingnamespace") {
                        scan.dynamic_markers.push("usingnamespace");
                    }
                }
                "test" => {
                    let mut k = i;
                    skip_zig_ws_and_comments(bytes, &mut k);
                    match bytes.get(k) {
                        Some(b'{') => {
                            scan.has_anonymous_test = true;
                        }
                        Some(b'"') => match read_zig_string(src, bytes, &mut k) {
                            Some((body, escaped)) => {
                                if body.is_empty() || escaped {
                                    scan.has_complex_test_name = true;
                                }
                                skip_zig_ws_and_comments(bytes, &mut k);
                                if bytes.get(k) == Some(&b'{') {
                                    scan.named_test_count += 1;
                                }
                                i = k;
                            }
                            None => {
                                scan.has_complex_test_name = true;
                            }
                        },
                        Some(b'\\') if bytes.get(k + 1) == Some(&b'\\') => {
                            scan.has_complex_test_name = true;
                        }
                        Some(b'@') if bytes.get(k + 1) == Some(&b'"') => {
                            scan.has_complex_test_name = true;
                        }
                        Some(&c) if c.is_ascii_alphabetic() || c == b'_' => {
                            k += 1;
                            while k < bytes.len()
                                && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                            {
                                k += 1;
                            }
                            skip_zig_ws_and_comments(bytes, &mut k);
                            if bytes.get(k) == Some(&b'{') {
                                scan.named_test_count += 1;
                            }
                            i = k;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            continue;
        }
        i += 1;
    }
    scan
}

/// Extracts the exact `--test-filter` string for a Zig `test "..."` or
/// `test ident` declaration from its source text.
fn extract_zig_test_filter(texts: &mut Texts, def: &Definition) -> Option<String> {
    let slice = texts.line_range(&def.location.file, def.declaration, def.location.end)?;
    let bytes = slice.as_bytes();
    let mut i = 0;
    skip_zig_ws_and_comments(bytes, &mut i);
    if !slice[i..].starts_with("test") {
        return None;
    }
    let after_kw = i + 4;
    if bytes
        .get(after_kw)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    i = after_kw;
    skip_zig_ws_and_comments(bytes, &mut i);
    match bytes.get(i) {
        Some(b'"') => {
            let (body, escaped) = read_zig_string(slice, bytes, &mut i)?;
            if body.is_empty() || escaped {
                return None;
            }
            Some(body)
        }
        Some(&c) if c.is_ascii_alphabetic() || c == b'_' => {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            Some(slice[start..i].to_owned())
        }
        _ => None,
    }
}

fn zig_soundness_checks(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    triggered_files: &BTreeSet<&str>,
    reasons: &mut Vec<Reason>,
) {
    let Some(zig) = &runner.zig else {
        return;
    };
    if zig.is_build {
        reasons.push(Reason::new(
            "runner-limit",
            "zig build test has no universal test-filter flag across build.zig scripts; running the full suite",
        ));
        return;
    }
    let Some(target_file) = zig.target_file.as_deref() else {
        return;
    };
    let ignored_files: HashSet<&str> = analysis
        .ignored
        .iter()
        .map(|n| n.subject.as_str())
        .collect();
    for (file, _) in &analysis.files {
        if ignored_files.contains(file.as_str()) || triggered_files.contains(file.as_str()) {
            continue;
        }
        if !file.ends_with(".zig") {
            reasons.push(Reason::new(
                "non-zig-change",
                format!("{file} changed: non-Zig changes cannot be proven safe for zig test --test-filter"),
            ));
        } else if file != target_file {
            reasons.push(Reason::new(
                "multi-file",
                format!("{file} changed outside {target_file}'s single-file Zig test graph"),
            ));
        }
    }
    if !analysis.files.iter().any(|(f, _)| f == target_file) {
        return;
    }
    if index.grammar(target_file) != Some(Grammar::Zig) {
        reasons.push(Reason::new(
            "unindexed",
            format!("{target_file} was not indexed with the Zig grammar"),
        ));
        return;
    }
    let Some(text) = workspace
        .source_path(target_file)
        .ok()
        .and_then(|p| justless_core::text::read_regular_to_string(&p).ok())
    else {
        reasons.push(Reason::new(
            "unindexed",
            format!("{target_file} could not be read for Zig test analysis"),
        ));
        return;
    };
    let scan = scan_zig_source(&text);
    if !scan.dynamic_markers.is_empty() {
        reasons.push(Reason::new(
            "dynamic-import",
            format!(
                "{target_file} uses {}, which can pull in tests outside direct symbol links",
                scan.dynamic_markers.join(", ")
            ),
        ));
    }
    if let Some(imp) = scan.external_imports.first() {
        reasons.push(Reason::new(
            "dynamic-import",
            format!(
                "{target_file} uses @import({imp}) outside std/builtin, which can pull in tests outside direct symbol links"
            ),
        ));
    }
    if scan.has_anonymous_test {
        reasons.push(Reason::new(
            "test-config",
            format!(
                "{target_file} contains an unnamed `test {{ ... }}` block that cannot be filtered by name"
            ),
        ));
    }
    if scan.has_complex_test_name {
        reasons.push(Reason::new(
            "test-config",
            format!(
                "{target_file} contains a complex or escaped Zig test name that cannot be filtered reliably"
            ),
        ));
    }
    let indexed_tests = index
        .definitions
        .iter()
        .filter(|d| d.test && d.location.file == target_file)
        .count();
    if scan.named_test_count != indexed_tests {
        reasons.push(Reason::new(
            "test-config",
            format!(
                "{target_file} has {} Zig test declarations but {} indexed; running the full suite",
                scan.named_test_count, indexed_tests
            ),
        ));
    }
    if analysis.compile_files.contains(target_file)
        && !analysis
            .seeds
            .iter()
            .any(|s| index.definitions[s.id].location.file == target_file)
    {
        reasons.push(Reason::new(
            "unlinked-change",
            format!("{target_file} changed outside indexed Zig definitions"),
        ));
    }
}

/// Zig (`zig test <file.zig>`): emit `--test-filter <name>` only when a single
/// unambiguous affected test block matches; otherwise fall back cleanly.
fn zig_plan(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
) -> std::result::Result<RunnerPlan, Reason> {
    let Some(zig) = &runner.zig else {
        return Ok(full_plan(runner, Vec::new()));
    };
    if zig.is_build {
        return Ok(full_plan(runner, Vec::new()));
    }
    let Some(target_file) = zig.target_file.as_deref() else {
        return Ok(full_plan(runner, Vec::new()));
    };
    let definitions = &index.definitions;
    let indexed = definitions
        .iter()
        .filter(|d| d.test && d.location.file == target_file)
        .count();
    let (tests, _) = gather(index, runner, analysis);
    let mut texts = Texts::new(workspace);
    let mut chosen = BTreeMap::<String, Selected>::new();
    for (&id, hit) in &tests {
        let def = &definitions[id];
        if !def.test || def.location.file != target_file {
            continue;
        }
        let Some(filter) = extract_zig_test_filter(&mut texts, def) else {
            return Err(Reason::new(
                "test-config",
                format!(
                    "could not extract an unambiguous Zig --test-filter name for {}",
                    name(def)
                ),
            ));
        };
        chosen.entry(filter.clone()).or_insert(Selected {
            id: filter,
            target: target_file.to_owned(),
            confidence: confidence(hit),
            why: hit.why.clone(),
        });
    }
    let mut plan = full_plan(runner, Vec::new());
    plan.indexed = indexed;
    plan.steps.clear();
    if chosen.is_empty() {
        plan.mode = Mode::Nothing;
        return Ok(plan);
    }
    if chosen.len() > 1 {
        return Err(Reason::new(
            "runner-limit",
            format!(
                "{} Zig tests affected in {target_file}; single --test-filter requires 1 matching test for cross-version soundness",
                chosen.len()
            ),
        ));
    }
    let filter = chosen.keys().next().cloned().unwrap();
    let mut argv = runner.base.clone();
    argv.push("--test-filter".into());
    argv.push(filter.clone());
    let mut step = Step::new(StepKind::Filtered, argv);
    step.names.insert("*".into(), vec![filter]);
    plan.mode = Mode::Subset;
    plan.selected = 1;
    plan.steps.push(step);
    plan.tests = chosen.into_values().collect();
    Ok(plan)
}

// ---------------------------------------------------------------------------
// Bazel (`bazel test` / `bazelisk test`) Zero-Dependency BUILD Graph & Planner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum StarTok {
    Ident(String),
    Str(String),
    Number,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Equal,
    Colon,
    Plus,
    Other(char),
}

fn tokenize_starlark(src: &str) -> Result<Vec<StarTok>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < len {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
            }
            b'\\' => {
                // Line continuation `\` followed by newline.
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else if i + 2 < len && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                    i += 3;
                } else {
                    out.push(StarTok::Other('\\'));
                    i += 1;
                }
            }
            b'#' => {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' => {
                out.push(StarTok::LParen);
                i += 1;
            }
            b')' => {
                out.push(StarTok::RParen);
                i += 1;
            }
            b'[' => {
                out.push(StarTok::LBracket);
                i += 1;
            }
            b']' => {
                out.push(StarTok::RBracket);
                i += 1;
            }
            b'{' => {
                out.push(StarTok::LBrace);
                i += 1;
            }
            b'}' => {
                out.push(StarTok::RBrace);
                i += 1;
            }
            b',' => {
                out.push(StarTok::Comma);
                i += 1;
            }
            b'=' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    out.push(StarTok::Other('='));
                    i += 2;
                } else {
                    out.push(StarTok::Equal);
                    i += 1;
                }
            }
            b':' => {
                out.push(StarTok::Colon);
                i += 1;
            }
            b'+' => {
                out.push(StarTok::Plus);
                i += 1;
            }
            b'"' | b'\'' => {
                let s = lex_star_string(src, &mut i, false)?;
                out.push(StarTok::Str(s));
            }
            b'r' | b'R' if i + 1 < len && matches!(bytes[i + 1], b'"' | b'\'') => {
                i += 1;
                let s = lex_star_string(src, &mut i, true)?;
                out.push(StarTok::Str(s));
            }
            b'b' | b'B' if i + 1 < len && matches!(bytes[i + 1], b'"' | b'\'') => {
                return Err("byte string literal in BUILD file".into());
            }
            b'0'..=b'9' => {
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
                {
                    i += 1;
                }
                out.push(StarTok::Number);
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                let start = i;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(StarTok::Ident(src[start..i].to_owned()));
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('?');
                out.push(StarTok::Other(ch));
                i += ch.len_utf8();
            }
        }
    }
    Ok(out)
}

fn lex_star_string(src: &str, pos: &mut usize, raw: bool) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let quote = bytes[*pos];
    let triple = *pos + 2 < len && bytes[*pos + 1] == quote && bytes[*pos + 2] == quote;
    *pos += if triple { 3 } else { 1 };
    let mut buf = String::new();
    while *pos < len {
        if triple {
            if *pos + 2 < len
                && bytes[*pos] == quote
                && bytes[*pos + 1] == quote
                && bytes[*pos + 2] == quote
            {
                *pos += 3;
                return Ok(buf);
            }
        } else if bytes[*pos] == quote {
            *pos += 1;
            return Ok(buf);
        } else if bytes[*pos] == b'\n' {
            return Err("unterminated single-line string literal".into());
        }
        if bytes[*pos] == b'\\' {
            if raw {
                buf.push('\\');
                *pos += 1;
                if *pos < len {
                    let ch = src[*pos..].chars().next().unwrap();
                    buf.push(ch);
                    *pos += ch.len_utf8();
                }
                continue;
            }
            *pos += 1;
            if *pos >= len {
                return Err("unterminated string escape".into());
            }
            match bytes[*pos] {
                b'\n' => *pos += 1,
                b'\r' if *pos + 1 < len && bytes[*pos + 1] == b'\n' => *pos += 2,
                b'n' => {
                    buf.push('\n');
                    *pos += 1;
                }
                b't' => {
                    buf.push('\t');
                    *pos += 1;
                }
                b'r' => {
                    buf.push('\r');
                    *pos += 1;
                }
                b'\\' => {
                    buf.push('\\');
                    *pos += 1;
                }
                b'"' => {
                    buf.push('"');
                    *pos += 1;
                }
                b'\'' => {
                    buf.push('\'');
                    *pos += 1;
                }
                _ => {
                    let ch = src[*pos..].chars().next().unwrap();
                    buf.push(ch);
                    *pos += ch.len_utf8();
                }
            }
            continue;
        }
        let ch = src[*pos..].chars().next().unwrap();
        buf.push(ch);
        *pos += ch.len_utf8();
    }
    Err("unterminated string literal".into())
}

fn is_standard_bazel_ruleset(bzl_label: &str) -> bool {
    let trimmed = bzl_label
        .strip_prefix("@@")
        .or_else(|| bzl_label.strip_prefix('@'))
        .unwrap_or("");
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return false;
    }
    let repo = trimmed.split("//").next().unwrap_or("");
    repo.starts_with("rules_")
        || repo.starts_with("io_bazel_rules_")
        || repo.starts_with("aspect_rules_")
        || matches!(repo, "bazel_tools" | "protobuf" | "com_google_protobuf")
}

fn is_bazel_test_rule(kind: &str) -> bool {
    matches!(
        kind,
        "cc_test"
            | "py_test"
            | "sh_test"
            | "java_test"
            | "go_test"
            | "rust_test"
            | "rust_doc_test"
            | "kt_jvm_test"
            | "swift_test"
            | "objc_test"
            | "js_test"
            | "ts_test"
    )
}

fn is_standard_bazel_rule(kind: &str) -> bool {
    is_bazel_test_rule(kind)
        || matches!(
            kind,
            "cc_library"
                | "cc_binary"
                | "cc_shared_library"
                | "cc_import"
                | "cc_proto_library"
                | "py_library"
                | "py_binary"
                | "py_proto_library"
                | "sh_library"
                | "sh_binary"
                | "java_library"
                | "java_binary"
                | "java_import"
                | "java_plugin"
                | "java_proto_library"
                | "java_lite_proto_library"
                | "go_library"
                | "go_binary"
                | "go_proto_library"
                | "rust_library"
                | "rust_binary"
                | "rust_proc_macro"
                | "rust_shared_library"
                | "rust_static_library"
                | "rust_proto_library"
                | "kt_jvm_library"
                | "kt_jvm_binary"
                | "kt_jvm_import"
                | "swift_library"
                | "swift_binary"
                | "swift_proto_library"
                | "objc_library"
                | "js_library"
                | "js_binary"
                | "ts_project"
                | "ts_config"
                | "proto_library"
                | "filegroup"
                | "alias"
                | "genrule"
                | "config_setting"
                | "constraint_setting"
                | "constraint_value"
                | "platform"
                | "toolchain"
                | "toolchain_type"
        )
}

#[derive(Debug, Clone)]
enum BazelBuildIssue {
    Parse(String),
    Macro(String),
    Dynamic(String),
}

#[derive(Debug, Clone)]
struct ParsedBazelTarget {
    pkg: String,
    name: String,
    label: String,
    kind: String,
    is_test: bool,
    manual: bool,
    /// Raw file-or-target entries from `srcs`, `hdrs`, `data`, etc.
    file_entries: Vec<String>,
    /// Raw target dependency entries from `deps`, `crate`, `embed`, `actual`, etc.
    dep_entries: Vec<String>,
    /// Raw `outs` output filenames (e.g. `genrule`).
    outs: Vec<String>,
    /// Resolved `actual` target label for `alias(...)`.
    alias_actual: Option<String>,
}

#[derive(Debug, Default)]
struct ParsedBazelPackage {
    pkg: String,
    build_file: String,
    targets: Vec<ParsedBazelTarget>,
    has_glob: bool,
    has_test_suite: bool,
    issues: Vec<BazelBuildIssue>,
}

enum AttrList {
    Static(Vec<String>),
    Glob,
    Dynamic(String),
}

enum AttrStr {
    Static(Option<String>),
    Dynamic(String),
}

struct StarParser<'a> {
    toks: &'a [StarTok],
    pos: usize,
    build_file: &'a str,
    pkg: &'a str,
}

impl<'a> StarParser<'a> {
    fn peek(&self) -> Option<&'a StarTok> {
        self.toks.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&'a StarTok> {
        self.toks.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<&'a StarTok> {
        let tok = self.toks.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &StarTok) -> Result<(), String> {
        match self.next() {
            Some(tok) if tok == expected => Ok(()),
            Some(other) => Err(format!("unexpected token {other:?}")),
            None => Err("unexpected end of file".into()),
        }
    }

    fn parse_concat_string(&mut self) -> Option<String> {
        let StarTok::Str(first) = self.peek()? else {
            return None;
        };
        let mut s = first.clone();
        self.pos += 1;
        while let Some(StarTok::Str(more)) = self.peek() {
            s.push_str(more);
            self.pos += 1;
        }
        Some(s)
    }

    /// Skips balanced expression until `,` or `)` at depth 0 (without consuming
    /// the delimiter), noting if `glob(` is seen inside.
    fn skip_expr(&mut self, saw_glob: &mut bool) -> Result<(), String> {
        let mut depth = 0usize;
        let mut consumed = false;
        while let Some(tok) = self.peek() {
            if depth == 0 && matches!(tok, StarTok::Comma | StarTok::RParen) {
                if !consumed {
                    return Err("empty expression".into());
                }
                return Ok(());
            }
            if let StarTok::Ident(id) = tok
                && id == "glob"
                && self.peek_at(1) == Some(&StarTok::LParen)
            {
                *saw_glob = true;
            }
            match tok {
                StarTok::LParen | StarTok::LBracket | StarTok::LBrace => {
                    depth += 1;
                    if depth > 64 {
                        return Err("expression nesting limit exceeded".into());
                    }
                }
                StarTok::RParen | StarTok::RBracket | StarTok::RBrace => {
                    if depth == 0 {
                        return Err("unmatched closing delimiter".into());
                    }
                    depth -= 1;
                }
                _ => {}
            }
            self.pos += 1;
            consumed = true;
        }
        if depth == 0 && consumed {
            Ok(())
        } else {
            Err("unclosed expression".into())
        }
    }

    /// Skips balanced `(...)` starting AT `StarTok::LParen`.
    fn skip_parens(&mut self, saw_glob: &mut bool) -> Result<(), String> {
        self.expect(&StarTok::LParen)?;
        let mut depth = 1usize;
        while let Some(tok) = self.peek() {
            if let StarTok::Ident(id) = tok
                && id == "glob"
                && self.peek_at(1) == Some(&StarTok::LParen)
            {
                *saw_glob = true;
            }
            match tok {
                StarTok::LParen | StarTok::LBracket | StarTok::LBrace => {
                    depth += 1;
                    if depth > 64 {
                        return Err("expression nesting limit exceeded".into());
                    }
                }
                StarTok::RParen | StarTok::RBracket | StarTok::RBrace => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(());
                    }
                    continue;
                }
                _ => {}
            }
            self.pos += 1;
        }
        Err("unclosed parentheses".into())
    }

    fn parse_attr_str(&mut self, attr: &str, saw_glob: &mut bool) -> Result<AttrStr, String> {
        if let Some(s) = self.parse_concat_string() {
            if matches!(self.peek(), Some(StarTok::Comma | StarTok::RParen)) {
                return Ok(AttrStr::Static(Some(s)));
            }
            self.skip_expr(saw_glob)?;
            return Ok(AttrStr::Dynamic(format!(
                "{} uses dynamic expression in `{attr}`",
                self.build_file
            )));
        }
        if matches!(self.peek(), Some(StarTok::Ident(id)) if id == "None")
            && matches!(self.peek_at(1), Some(StarTok::Comma | StarTok::RParen))
        {
            self.pos += 1;
            return Ok(AttrStr::Static(None));
        }
        let hint = self.dynamic_hint();
        self.skip_expr(saw_glob)?;
        Ok(AttrStr::Dynamic(format!(
            "{} uses dynamic `{attr}` ({hint})",
            self.build_file
        )))
    }

    fn parse_attr_list(
        &mut self,
        attr: &str,
        allow_glob: bool,
        saw_glob: &mut bool,
    ) -> Result<AttrList, String> {
        if matches!(self.peek(), Some(StarTok::Ident(id)) if id == "None")
            && matches!(self.peek_at(1), Some(StarTok::Comma | StarTok::RParen))
        {
            self.pos += 1;
            return Ok(AttrList::Static(Vec::new()));
        }
        if matches!(self.peek(), Some(StarTok::Ident(id)) if id == "glob")
            && self.peek_at(1) == Some(&StarTok::LParen)
        {
            self.pos += 1;
            self.skip_parens(saw_glob)?;
            *saw_glob = true;
            if matches!(self.peek(), Some(StarTok::Comma | StarTok::RParen)) {
                return if allow_glob {
                    Ok(AttrList::Glob)
                } else {
                    Ok(AttrList::Dynamic(format!(
                        "{} uses glob(...) in `{attr}`",
                        self.build_file
                    )))
                };
            }
            self.skip_expr(saw_glob)?;
            return Ok(AttrList::Dynamic(format!(
                "{} uses dynamic `{attr}` (combined with glob(...))",
                self.build_file
            )));
        }
        if self.peek() == Some(&StarTok::LBracket) {
            let start = self.pos;
            self.pos += 1;
            let mut items = Vec::new();
            let mut ok = true;
            while let Some(tok) = self.peek() {
                if tok == &StarTok::RBracket {
                    self.pos += 1;
                    break;
                }
                if let Some(s) = self.parse_concat_string() {
                    items.push(s);
                    match self.peek() {
                        Some(StarTok::Comma) => self.pos += 1,
                        Some(StarTok::RBracket) => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && matches!(self.peek(), Some(StarTok::Comma | StarTok::RParen)) {
                return Ok(AttrList::Static(items));
            }
            // Rewind and skip entire dynamic expression cleanly.
            self.pos = start;
            let hint = self.dynamic_hint();
            self.skip_expr(saw_glob)?;
            return Ok(AttrList::Dynamic(format!(
                "{} uses dynamic `{attr}` ({hint})",
                self.build_file
            )));
        }
        let hint = self.dynamic_hint();
        self.skip_expr(saw_glob)?;
        Ok(AttrList::Dynamic(format!(
            "{} uses dynamic `{attr}` ({hint})",
            self.build_file
        )))
    }

    fn dynamic_hint(&self) -> String {
        match (self.peek(), self.peek_at(1)) {
            (Some(StarTok::Ident(id)), Some(StarTok::LParen)) => format!("{id}(...)"),
            (Some(StarTok::Ident(id)), _) => format!("variable `{id}`"),
            (Some(StarTok::LBracket), _) => "computed list expression".into(),
            _ => "computed expression".into(),
        }
    }

    fn parse_package(mut self) -> ParsedBazelPackage {
        let mut parsed = ParsedBazelPackage {
            pkg: self.pkg.to_owned(),
            build_file: self.build_file.to_owned(),
            ..ParsedBazelPackage::default()
        };
        let mut std_loads = BTreeMap::<String, String>::new();
        let mut custom_loads = BTreeMap::<String, String>::new();
        let mut seen_names = BTreeSet::<String>::new();

        while let Some(tok) = self.peek() {
            let StarTok::Ident(ident) = tok else {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} has top-level Starlark syntax that cannot be verified statically",
                    self.build_file
                )));
                return parsed;
            };
            let ident = ident.clone();
            if matches!(
                ident.as_str(),
                "if" | "for" | "def" | "elif" | "else" | "return"
            ) {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} uses top-level `{ident}` control flow",
                    self.build_file
                )));
                return parsed;
            }
            // Top-level assignment `VAR = expr`.
            if self.peek_at(1) == Some(&StarTok::Equal) {
                self.pos += 2;
                if let Err(err) = self.skip_top_level_assignment(&mut parsed.has_glob) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }
            if self.peek_at(1) != Some(&StarTok::LParen) {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} has top-level statement starting with `{ident}`",
                    self.build_file
                )));
                return parsed;
            }
            self.pos += 1; // consume ident; next is LParen

            if ident == "load" {
                if let Err(err) = self.parse_load(&mut std_loads, &mut custom_loads) {
                    parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }
            if matches!(ident.as_str(), "package" | "licenses") {
                if let Err(err) = self.skip_parens(&mut parsed.has_glob) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }
            if ident == "exports_files" {
                if let Err(err) = self.parse_exports_files(&mut parsed) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }

            if let Some(bzl) = custom_loads.get(&ident) {
                parsed.issues.push(BazelBuildIssue::Macro(format!(
                    "{} calls custom Starlark macro `{ident}` loaded from {bzl}",
                    self.build_file
                )));
                if let Err(err) = self.skip_parens(&mut parsed.has_glob) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }

            let canonical = std_loads
                .get(&ident)
                .map(String::as_str)
                .unwrap_or(ident.as_str())
                .to_owned();

            if canonical == "test_suite" {
                parsed.has_test_suite = true;
                if let Err(err) = self.skip_parens(&mut parsed.has_glob) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }

            if !is_standard_bazel_rule(&canonical) {
                parsed.issues.push(BazelBuildIssue::Macro(format!(
                    "{} calls non-standard rule or macro `{ident}`",
                    self.build_file
                )));
                if let Err(err) = self.skip_parens(&mut parsed.has_glob) {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
                continue;
            }

            match self.parse_rule_call(&canonical, &mut parsed) {
                Ok(Some(target)) => {
                    if !seen_names.insert(target.name.clone()) {
                        parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                            "{} defines duplicate target name `{}`",
                            self.build_file, target.name
                        )));
                    } else {
                        parsed.targets.push(target);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    parsed.issues.push(BazelBuildIssue::Parse(format!(
                        "{}: {err}",
                        self.build_file
                    )));
                    return parsed;
                }
            }
        }
        parsed
    }

    fn skip_top_level_assignment(&mut self, saw_glob: &mut bool) -> Result<(), String> {
        let mut depth = 0usize;
        let mut consumed = false;
        let mut after_op = false;
        while let Some(tok) = self.peek() {
            if depth == 0 && consumed && !after_op {
                // Stop when the next top-level statement starts:
                // `ident (` or `ident =` or control-flow keyword.
                if let StarTok::Ident(id) = tok
                    && (matches!(self.peek_at(1), Some(StarTok::LParen | StarTok::Equal))
                        || matches!(
                            id.as_str(),
                            "if" | "for" | "def" | "elif" | "else" | "return"
                        ))
                {
                    return Ok(());
                }
            }
            if let StarTok::Ident(id) = tok
                && id == "glob"
                && self.peek_at(1) == Some(&StarTok::LParen)
            {
                *saw_glob = true;
            }
            let is_op = matches!(
                tok,
                StarTok::Plus | StarTok::Comma | StarTok::Colon | StarTok::Other(_)
            );
            match tok {
                StarTok::LParen | StarTok::LBracket | StarTok::LBrace => {
                    depth += 1;
                    if depth > 64 {
                        return Err("expression nesting limit exceeded".into());
                    }
                }
                StarTok::RParen | StarTok::RBracket | StarTok::RBrace => {
                    if depth == 0 {
                        return Err("unmatched closing delimiter".into());
                    }
                    depth -= 1;
                }
                _ => {}
            }
            after_op = depth == 0 && is_op;
            self.pos += 1;
            consumed = true;
        }
        if depth == 0 && consumed {
            Ok(())
        } else {
            Err("unclosed top-level assignment".into())
        }
    }

    fn parse_load(
        &mut self,
        std_loads: &mut BTreeMap<String, String>,
        custom_loads: &mut BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.expect(&StarTok::LParen)?;
        let Some(bzl_label) = self.parse_concat_string() else {
            return Err("load(...) has non-literal module path".into());
        };
        let is_std = is_standard_bazel_ruleset(&bzl_label);
        while let Some(tok) = self.peek() {
            if tok == &StarTok::RParen {
                self.pos += 1;
                return Ok(());
            }
            if tok == &StarTok::Comma {
                self.pos += 1;
                continue;
            }
            if let Some(sym) = self.parse_concat_string() {
                if is_std && is_standard_bazel_rule(&sym) {
                    std_loads.insert(sym.clone(), sym);
                } else {
                    custom_loads.insert(sym, bzl_label.clone());
                }
            } else if let StarTok::Ident(alias) = tok
                && self.peek_at(1) == Some(&StarTok::Equal)
            {
                let alias = alias.clone();
                self.pos += 2;
                let Some(sym) = self.parse_concat_string() else {
                    return Err("load(...) alias has non-literal symbol name".into());
                };
                if is_std && is_standard_bazel_rule(&sym) {
                    std_loads.insert(alias, sym);
                } else {
                    custom_loads.insert(alias, bzl_label.clone());
                }
            } else {
                return Err("load(...) has non-literal symbol argument".into());
            }
        }
        Err("unclosed load(...)".into())
    }

    fn parse_exports_files(&mut self, parsed: &mut ParsedBazelPackage) -> Result<(), String> {
        self.expect(&StarTok::LParen)?;
        let mut first_arg = true;
        while let Some(tok) = self.peek() {
            if tok == &StarTok::RParen {
                self.pos += 1;
                return Ok(());
            }
            if tok == &StarTok::Comma {
                self.pos += 1;
                continue;
            }
            if let StarTok::Ident(kw) = tok
                && self.peek_at(1) == Some(&StarTok::Equal)
            {
                let kw = kw.clone();
                self.pos += 2;
                if kw == "srcs" {
                    match self.parse_attr_list("srcs", true, &mut parsed.has_glob)? {
                        AttrList::Static(_) | AttrList::Glob => {}
                        AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                    }
                } else {
                    self.skip_expr(&mut parsed.has_glob)?;
                }
            } else if first_arg {
                match self.parse_attr_list("exports_files", true, &mut parsed.has_glob)? {
                    AttrList::Static(_) | AttrList::Glob => {}
                    AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                }
            } else {
                self.skip_expr(&mut parsed.has_glob)?;
            }
            first_arg = false;
        }
        Err("unclosed exports_files(...)".into())
    }

    fn parse_rule_call(
        &mut self,
        kind: &str,
        parsed: &mut ParsedBazelPackage,
    ) -> Result<Option<ParsedBazelTarget>, String> {
        self.expect(&StarTok::LParen)?;
        let mut name: Option<String> = None;
        let mut manual = false;
        let mut file_entries = Vec::<String>::new();
        let mut dep_entries = Vec::<String>::new();
        let mut outs = Vec::<String>::new();
        let mut alias_actual: Option<String> = None;
        let mut closed = false;

        while let Some(tok) = self.peek() {
            if tok == &StarTok::RParen {
                self.pos += 1;
                closed = true;
                break;
            }
            if tok == &StarTok::Comma {
                self.pos += 1;
                continue;
            }
            let StarTok::Ident(attr) = tok else {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} passes positional or unpacked arguments to `{kind}`",
                    self.build_file
                )));
                self.skip_expr(&mut parsed.has_glob)?;
                continue;
            };
            if self.peek_at(1) != Some(&StarTok::Equal) {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} passes positional argument to `{kind}`",
                    self.build_file
                )));
                self.skip_expr(&mut parsed.has_glob)?;
                continue;
            }
            let attr = attr.clone();
            self.pos += 2;
            match attr.as_str() {
                "name" => match self.parse_attr_str("name", &mut parsed.has_glob)? {
                    AttrStr::Static(Some(v)) => name = Some(v),
                    AttrStr::Static(None) => parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                        "{} has empty `name` in `{kind}`",
                        self.build_file
                    ))),
                    AttrStr::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                "srcs"
                | "hdrs"
                | "textual_hdrs"
                | "data"
                | "compile_data"
                | "resources"
                | "additional_linker_inputs" => {
                    match self.parse_attr_list(&attr, true, &mut parsed.has_glob)? {
                        AttrList::Static(list) => file_entries.extend(list),
                        AttrList::Glob => {}
                        AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                    }
                }
                "main" | "crate_root" => match self.parse_attr_str(&attr, &mut parsed.has_glob)? {
                    AttrStr::Static(Some(v)) => file_entries.push(v),
                    AttrStr::Static(None) => {}
                    AttrStr::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                "deps"
                | "implementation_deps"
                | "runtime_deps"
                | "exports"
                | "proc_macro_deps"
                | "embed"
                | "tools"
                | "exec_tools"
                | "plugins"
                | "exported_plugins"
                | "toolchains" => {
                    match self.parse_attr_list(&attr, false, &mut parsed.has_glob)? {
                        AttrList::Static(list) => dep_entries.extend(list),
                        AttrList::Glob => unreachable!(),
                        AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                    }
                }
                "crate" => match self.parse_attr_str("crate", &mut parsed.has_glob)? {
                    AttrStr::Static(Some(v)) => dep_entries.push(v),
                    AttrStr::Static(None) => {}
                    AttrStr::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                "actual" => match self.parse_attr_str("actual", &mut parsed.has_glob)? {
                    AttrStr::Static(Some(v)) => {
                        dep_entries.push(v.clone());
                        if kind == "alias" {
                            alias_actual = Some(v);
                        }
                    }
                    AttrStr::Static(None) => {}
                    AttrStr::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                "outs" => match self.parse_attr_list("outs", false, &mut parsed.has_glob)? {
                    AttrList::Static(list) => outs.extend(list),
                    AttrList::Glob => unreachable!(),
                    AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                "tags" => match self.parse_attr_list("tags", false, &mut parsed.has_glob)? {
                    AttrList::Static(list) => {
                        if list.iter().any(|t| t == "manual") {
                            manual = true;
                        }
                    }
                    AttrList::Glob => unreachable!(),
                    AttrList::Dynamic(msg) => parsed.issues.push(BazelBuildIssue::Dynamic(msg)),
                },
                _ => {
                    self.skip_expr(&mut parsed.has_glob)?;
                }
            }
        }
        if !closed {
            return Err(format!("unclosed `{kind}(...)` call"));
        }

        let Some(name) = name else {
            if parsed.issues.is_empty() {
                parsed.issues.push(BazelBuildIssue::Dynamic(format!(
                    "{} defines `{kind}` without a static `name`",
                    self.build_file
                )));
            }
            return Ok(None);
        };
        let label = format!("//{}:{name}", self.pkg);
        Ok(Some(ParsedBazelTarget {
            pkg: self.pkg.to_owned(),
            name,
            label,
            kind: kind.to_owned(),
            is_test: is_bazel_test_rule(kind),
            manual,
            file_entries,
            dep_entries,
            outs,
            alias_actual,
        }))
    }
}

fn parse_bazel_build_file(pkg: &str, build_file: &str, src: &str) -> ParsedBazelPackage {
    let toks = match tokenize_starlark(src) {
        Ok(toks) => toks,
        Err(err) => {
            return ParsedBazelPackage {
                pkg: pkg.to_owned(),
                build_file: build_file.to_owned(),
                issues: vec![BazelBuildIssue::Parse(format!("{build_file}: {err}"))],
                ..ParsedBazelPackage::default()
            };
        }
    };
    StarParser {
        toks: &toks,
        pos: 0,
        build_file,
        pkg,
    }
    .parse_package()
}

enum BazelLabel {
    External,
    Local { pkg: String, name: String },
}

fn bazel_clean_segments(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains(':')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn resolve_bazel_label(current_pkg: &str, raw: &str) -> Result<BazelLabel, String> {
    let normalized = raw
        .strip_prefix("@@//")
        .or_else(|| raw.strip_prefix("@//"))
        .map(|rest| format!("//{rest}"));
    let raw = normalized.as_deref().unwrap_or(raw);
    if raw.starts_with('@') {
        return Ok(BazelLabel::External);
    }
    if let Some(rest) = raw.strip_prefix("//") {
        if let Some((pkg, name)) = rest.split_once(':') {
            if !(pkg.is_empty() || bazel_clean_segments(pkg)) || !bazel_clean_segments(name) {
                return Err(format!("invalid Bazel label `{raw}`"));
            }
            return Ok(BazelLabel::Local {
                pkg: pkg.to_owned(),
                name: name.to_owned(),
            });
        }
        if !bazel_clean_segments(rest) {
            return Err(format!("invalid Bazel label `{raw}`"));
        }
        let name = rest.rsplit('/').next().unwrap_or(rest);
        return Ok(BazelLabel::Local {
            pkg: rest.to_owned(),
            name: name.to_owned(),
        });
    }
    if let Some(name) = raw.strip_prefix(':') {
        if !bazel_clean_segments(name) {
            return Err(format!("invalid Bazel label `{raw}`"));
        }
        return Ok(BazelLabel::Local {
            pkg: current_pkg.to_owned(),
            name: name.to_owned(),
        });
    }
    let name = raw.strip_prefix("./").unwrap_or(raw);
    if !bazel_clean_segments(name) {
        return Err(format!("invalid Bazel path `{raw}`"));
    }
    Ok(BazelLabel::Local {
        pkg: current_pkg.to_owned(),
        name: name.to_owned(),
    })
}

fn has_bazel_output_prefix(rel_to_root: &str) -> bool {
    rel_to_root.split('/').any(|seg| seg.starts_with("bazel-"))
}

struct BazelTargetNode {
    pkg: String,
    label: String,
    is_test: bool,
    is_alias: bool,
    manual: bool,
    deps: BTreeSet<String>,
}

struct BazelWorkspaceGraph {
    /// `pkg` (relative to `runner.root`, `""` for root) -> parsed package metadata.
    packages: BTreeMap<String, ParsedBazelPackage>,
    /// Canonical `//pkg:target` -> node.
    targets: BTreeMap<String, BazelTargetNode>,
    /// Workspace-relative file path -> set of target labels that directly list it.
    file_owners: BTreeMap<String, BTreeSet<String>>,
    /// Nested Bazel sub-workspace dirs (workspace-relative) under `runner.root`.
    sub_workspaces: Vec<String>,
    /// Workspace-wide soundness issues discovered while building the graph.
    issues: Vec<Reason>,
}

impl BazelWorkspaceGraph {
    fn build(workspace: &Workspace, index: &Index, runner: &Runner) -> Self {
        let mut graph = Self {
            packages: BTreeMap::new(),
            targets: BTreeMap::new(),
            file_owners: BTreeMap::new(),
            sub_workspaces: Vec::new(),
            issues: Vec::new(),
        };

        // 1. Discover nested Bazel sub-workspaces under `runner.root`.
        let mut sub_set = BTreeSet::new();
        for file in index.files.keys() {
            if !runner.contains(file) {
                continue;
            }
            let name = file_name(file);
            if matches!(
                name,
                "MODULE.bazel" | "WORKSPACE.bazel" | "WORKSPACE" | "REPO.bazel"
            ) {
                let dir = file_dir(file);
                if dir != runner.root {
                    sub_set.insert(dir.to_owned());
                }
            }
        }
        graph.sub_workspaces = sub_set.into_iter().collect();

        // 2. Read `.bazelignore` directories (if present at `runner.root`).
        let mut bazel_ignores = Vec::<String>::new();
        let ignore_rel = join_rel(&runner.root, ".bazelignore");
        match crate::runners::read_config(workspace, &ignore_rel) {
            Ok(Some(text)) => {
                for line in text.lines() {
                    let entry = line
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_start_matches("./")
                        .trim_end_matches('/');
                    if !entry.is_empty() {
                        bazel_ignores.push(join_rel(&runner.root, entry));
                    }
                }
            }
            Ok(None) => {}
            Err(why) => {
                graph.issues.push(Reason::new("workspace-config", why));
            }
        }

        // Check if any BUILD/BUILD.bazel/*.bzl file under `runner.root` was skipped by the index.
        for (skipped_path, why) in &index.refresh.skipped {
            let name = file_name(skipped_path);
            if runner.contains(skipped_path)
                && (matches!(name, "BUILD" | "BUILD.bazel") || name.ends_with(".bzl"))
            {
                graph.issues.push(Reason::new(
                    "bazel-parse",
                    format!("{skipped_path} was skipped by the index ({why})"),
                ));
            }
        }

        // 3. Collect BUILD / BUILD.bazel files per package (`BUILD.bazel` wins over `BUILD`).
        let mut build_files = BTreeMap::<String, String>::new();
        for file in index.files.keys() {
            if !runner.contains(file) {
                continue;
            }
            let name = file_name(file);
            if !matches!(name, "BUILD" | "BUILD.bazel") {
                continue;
            }
            let rel_root = runner.relative(file);
            if has_bazel_output_prefix(rel_root) {
                continue;
            }
            if graph.sub_workspaces.iter().any(|sub| under(file, sub)) {
                continue;
            }
            if bazel_ignores.iter().any(|ign| under(file, ign)) {
                continue;
            }
            let pkg_ws_dir = file_dir(file);
            let pkg = if runner.root.is_empty() {
                pkg_ws_dir.to_owned()
            } else if pkg_ws_dir == runner.root {
                String::new()
            } else {
                pkg_ws_dir
                    .strip_prefix(&runner.root)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .unwrap_or(pkg_ws_dir)
                    .to_owned()
            };
            let entry = build_files.entry(pkg).or_insert_with(|| file.clone());
            if name == "BUILD.bazel" {
                *entry = file.clone();
            }
        }

        // 4. Parse every BUILD file.
        let mut raw_targets = Vec::<ParsedBazelTarget>::new();
        let mut output_producers = BTreeMap::<String, String>::new();
        for (pkg, build_file) in build_files {
            let text = match workspace
                .source_path(&build_file)
                .ok()
                .and_then(|p| justless_core::text::read_regular_to_string(&p).ok())
            {
                Some(text) => text,
                None => {
                    graph.issues.push(Reason::new(
                        "bazel-parse",
                        format!("{build_file} could not be read"),
                    ));
                    continue;
                }
            };
            let parsed = parse_bazel_build_file(&pkg, &build_file, &text);
            for issue in &parsed.issues {
                match issue {
                    BazelBuildIssue::Parse(msg) => {
                        graph.issues.push(Reason::new("bazel-parse", msg.clone()));
                    }
                    BazelBuildIssue::Macro(msg) => {
                        graph.issues.push(Reason::new("bazel-macro", msg.clone()));
                    }
                    BazelBuildIssue::Dynamic(msg) => {
                        graph.issues.push(Reason::new("bazel-dynamic", msg.clone()));
                    }
                }
            }
            for target in &parsed.targets {
                for out in &target.outs {
                    if let Ok(BazelLabel::Local { pkg: op, name: on }) =
                        resolve_bazel_label(&target.pkg, out)
                    {
                        output_producers.insert(format!("//{op}:{on}"), target.label.clone());
                    }
                }
            }
            raw_targets.extend(parsed.targets.clone());
            graph.packages.insert(pkg, parsed);
        }

        // 5. Register all declared rule targets first.
        let mut alias_targets = BTreeMap::<String, String>::new();
        for t in &raw_targets {
            if t.kind == "alias"
                && let Some(actual) = &t.alias_actual
                && let Ok(BazelLabel::Local { pkg, name }) = resolve_bazel_label(&t.pkg, actual)
            {
                alias_targets.insert(t.label.clone(), format!("//{pkg}:{name}"));
            }
            graph.targets.insert(
                t.label.clone(),
                BazelTargetNode {
                    pkg: t.pkg.clone(),
                    label: t.label.clone(),
                    is_test: t.is_test,
                    is_alias: t.kind == "alias",
                    manual: t.manual,
                    deps: BTreeSet::new(),
                },
            );
        }

        // Resolve aliases that point (transitively) to a test target.
        for (alias_label, initial_actual) in &alias_targets {
            let mut cur = initial_actual.as_str();
            let mut visited = BTreeSet::from([alias_label.as_str()]);
            let mut points_to_test = false;
            while visited.insert(cur) {
                if let Some(node) = graph.targets.get(cur)
                    && node.is_test
                {
                    points_to_test = true;
                    break;
                }
                if let Some(next) = alias_targets.get(cur) {
                    cur = next.as_str();
                } else {
                    break;
                }
            }
            if points_to_test && let Some(node) = graph.targets.get_mut(alias_label) {
                node.is_test = true;
            }
        }

        // 6. Wire dependency edges and file ownership across packages.
        let declared_labels: BTreeSet<String> = graph.targets.keys().cloned().collect();
        for t in &raw_targets {
            for raw_dep in &t.dep_entries {
                match resolve_bazel_label(&t.pkg, raw_dep) {
                    Ok(BazelLabel::External) => {}
                    Ok(BazelLabel::Local { pkg, name }) => {
                        let dep_label = format!("//{pkg}:{name}");
                        if declared_labels.contains(&dep_label) {
                            if let Some(node) = graph.targets.get_mut(&t.label) {
                                node.deps.insert(dep_label);
                            }
                        } else if let Some(producer) = output_producers.get(&dep_label) {
                            if let Some(node) = graph.targets.get_mut(&t.label) {
                                node.deps.insert(producer.clone());
                            }
                        } else {
                            graph.issues.push(Reason::new(
                                "bazel-unresolved-dep",
                                format!(
                                    "{} depends on {dep_label}, which was not found as a static Bazel target",
                                    t.label
                                ),
                            ));
                        }
                    }
                    Err(err) => {
                        graph.issues.push(Reason::new(
                            "bazel-dynamic",
                            format!("{} has {err}", t.label),
                        ));
                    }
                }
            }
            for raw_file in &t.file_entries {
                match resolve_bazel_label(&t.pkg, raw_file) {
                    Ok(BazelLabel::External) => {}
                    Ok(BazelLabel::Local { pkg, name }) => {
                        let candidate_label = format!("//{pkg}:{name}");
                        if declared_labels.contains(&candidate_label) {
                            if let Some(node) = graph.targets.get_mut(&t.label) {
                                node.deps.insert(candidate_label);
                            }
                        } else if let Some(producer) = output_producers.get(&candidate_label) {
                            if let Some(node) = graph.targets.get_mut(&t.label) {
                                node.deps.insert(producer.clone());
                            }
                        } else {
                            let ws_file = join_rel(&runner.root, &join_rel(&pkg, &name));
                            graph
                                .file_owners
                                .entry(ws_file)
                                .or_default()
                                .insert(t.label.clone());
                        }
                    }
                    Err(err) => {
                        graph.issues.push(Reason::new(
                            "bazel-dynamic",
                            format!("{} has {err}", t.label),
                        ));
                    }
                }
            }
        }

        graph
    }

    /// Deepest Bazel package owning `ws_file` (under `runner.root`).
    fn owning_package<'a>(
        &'a self,
        runner: &Runner,
        ws_file: &str,
    ) -> Option<&'a ParsedBazelPackage> {
        let rel = runner.relative(ws_file);
        let mut dir = file_dir(rel).to_owned();
        loop {
            if let Some(pkg) = self.packages.get(&dir) {
                return Some(pkg);
            }
            if dir.is_empty() {
                return None;
            }
            dir = file_dir(&dir).to_owned();
        }
    }
}

fn plan_bazel_runner(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    shared_schemas: &BTreeSet<String>,
    no_fallback: bool,
) -> RunnerPlan {
    let mut reasons: Vec<Reason> = analysis.file_level.values().cloned().collect();
    if let Some(why) = &runner.unreadable {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    if let Some(why) = &runner.discovery.custom {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    let Some(bazel_cfg) = &runner.bazel else {
        reasons.push(Reason::new(
            "runner-facts",
            "missing Bazel target scope configuration",
        ));
        return escalate(runner, full_plan(runner, Vec::new()), reasons, no_fallback);
    };

    let explicit_ignored: HashSet<&str> = analysis
        .ignored
        .iter()
        .filter(|note| note.detail == "no test impact (test.ignore)")
        .map(|note| note.subject.as_str())
        .collect();

    let mut triggered_files = BTreeSet::<&str>::new();
    for (file, _) in &analysis.files {
        if explicit_ignored.contains(file.as_str()) {
            continue;
        }
        if is_schema_migration_file(file) {
            triggered_files.insert(file.as_str());
            reasons.push(Reason::new(
                "schema-migration",
                format!("{file} is a schema migration file; running the full suite"),
            ));
            continue;
        }
        if shared_schemas.contains(file) {
            triggered_files.insert(file.as_str());
            reasons.push(Reason::new(
                "schema-unbounded",
                format!(
                    "{file} is a shared schema file; Bazel impact cannot be bounded statically"
                ),
            ));
            continue;
        }
        if !runner.contains(file) && file.contains('/') {
            continue;
        }
        if let Some(reason) = file_trigger(workspace, index, runner, file) {
            triggered_files.insert(file.as_str());
            reasons.push(reason);
        }
    }

    let graph = BazelWorkspaceGraph::build(workspace, index, runner);
    reasons.extend(graph.issues.iter().cloned());

    let in_scope_pkg = |pkg: &str| bazel_cfg.scopes.iter().any(|scope| scope.contains_pkg(pkg));
    for pkg in graph.packages.values() {
        if pkg.has_test_suite && in_scope_pkg(&pkg.pkg) {
            reasons.push(Reason::new(
                "bazel-dynamic",
                format!(
                    "{} defines test_suite(...), which can include manual or tag-filtered tests",
                    pkg.build_file
                ),
            ));
        }
    }

    // Map each changed file under `runner.root` to its owning static Bazel target(s).
    let mut direct_seeds = BTreeMap::<String, String>::new();
    for (file, _) in &analysis.files {
        if !runner.contains(file) {
            continue;
        }
        if explicit_ignored.contains(file.as_str()) || triggered_files.contains(file.as_str()) {
            continue;
        }
        if let Some(sub) = graph.sub_workspaces.iter().find(|sub| under(file, sub)) {
            reasons.push(Reason::new(
                "bazel-unowned",
                format!(
                    "{file} changed inside nested Bazel workspace {sub}; local override impact cannot be proven"
                ),
            ));
            continue;
        }
        let owner_pkg = graph.owning_package(runner, file);
        if let Some(pkg) = owner_pkg
            && pkg.has_glob
        {
            reasons.push(Reason::new(
                "bazel-dynamic",
                format!(
                    "{} uses glob(...), so affected targets for {file} cannot be determined statically",
                    pkg.build_file
                ),
            ));
            continue;
        }
        let owners = graph.file_owners.get(file);
        if analysis.deleted.contains(file) {
            if owners.is_none() && inert(file) {
                continue;
            }
            reasons.push(Reason::new(
                "deleted-module",
                format!("{file} was deleted; Bazel target impact cannot be verified statically"),
            ));
            continue;
        }
        match owners {
            Some(labels) if !labels.is_empty() => {
                for label in labels {
                    direct_seeds
                        .entry(label.clone())
                        .or_insert_with(|| file.clone());
                }
            }
            _ => {
                if inert(file) {
                    continue;
                }
                let where_desc = owner_pkg
                    .map(|pkg| pkg.build_file.as_str())
                    .unwrap_or("any Bazel BUILD file");
                reasons.push(Reason::new(
                    "bazel-unowned",
                    format!(
                        "{file} does not map to any static srcs/hdrs/data entry in {where_desc}"
                    ),
                ));
            }
        }
    }

    // Build reverse dependency adjacency list across workspace targets.
    let mut rev_deps = HashMap::<&str, Vec<&str>>::new();
    for node in graph.targets.values() {
        for dep in &node.deps {
            rev_deps
                .entry(dep.as_str())
                .or_default()
                .push(node.label.as_str());
        }
    }
    for list in rev_deps.values_mut() {
        list.sort_unstable();
        list.dedup();
    }

    // BFS over reverse deps from every directly modified target, keeping shortest chain.
    let mut reached = BTreeMap::<String, (String, Vec<String>)>::new();
    let mut queue = VecDeque::<String>::new();
    for (seed_label, file) in &direct_seeds {
        if graph.targets.contains_key(seed_label) {
            reached.insert(seed_label.clone(), (file.clone(), vec![seed_label.clone()]));
            queue.push_back(seed_label.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        let (file, chain) = reached[&cur].clone();
        if let Some(parents) = rev_deps.get(cur.as_str()) {
            for &parent in parents {
                if !reached.contains_key(parent) {
                    let mut next_chain = Vec::with_capacity(chain.len() + 1);
                    next_chain.push(parent.to_owned());
                    next_chain.extend(chain.iter().cloned());
                    reached.insert(parent.to_owned(), (file.clone(), next_chain));
                    queue.push_back(parent.to_owned());
                }
            }
        }
    }

    let indexed = graph
        .targets
        .values()
        .filter(|node| node.is_test && !node.manual && in_scope_pkg(&node.pkg))
        .count();

    let mut selected_tests = Vec::<Selected>::new();
    let mut selected_labels = Vec::<String>::new();
    let mut in_scope_non_tests = Vec::<String>::new();

    for (label, (file, chain)) in &reached {
        let Some(node) = graph.targets.get(label) else {
            continue;
        };
        if node.manual || !in_scope_pkg(&node.pkg) {
            continue;
        }
        if node.is_test {
            let why = if chain.len() == 1 {
                format!("changed source {file} in {label}")
            } else {
                format!("{} (changed {file})", chain.join(" -> "))
            };
            let target_pkg = if node.pkg.is_empty() {
                "//".to_owned()
            } else {
                format!("//{}", node.pkg)
            };
            selected_labels.push(label.clone());
            selected_tests.push(Selected {
                id: label.clone(),
                target: target_pkg,
                confidence: "exact",
                why,
            });
        } else {
            in_scope_non_tests.push(label.clone());
        }
    }

    // Ensure every affected non-test target inside scope is built by at least one
    // selected in-scope test target (unless `--build_tests_only`, wait: checking
    // unconditionally guarantees compile errors in untested in-scope targets are
    // never silently skipped).
    if !in_scope_non_tests.is_empty() {
        let mut covered = BTreeSet::<&str>::new();
        let mut fwd_q = VecDeque::<&str>::new();
        for label in &selected_labels {
            if covered.insert(label.as_str()) {
                fwd_q.push_back(label.as_str());
            }
        }
        while let Some(cur) = fwd_q.pop_front() {
            if let Some(node) = graph.targets.get(cur) {
                for dep in &node.deps {
                    if covered.insert(dep.as_str()) {
                        fwd_q.push_back(dep.as_str());
                    }
                }
            }
        }
        for target in &in_scope_non_tests {
            if covered.contains(target.as_str()) {
                continue;
            }
            // An `alias` builds only its resolved `actual` target; if following
            // alias links reaches a target already built by a selected test, it
            // is covered.
            if let Some(node) = graph.targets.get(target)
                && node.is_alias
            {
                let mut seen = BTreeSet::from([target.as_str()]);
                let mut cur = node;
                let mut alias_covered = false;
                while cur.is_alias && cur.deps.len() == 1 {
                    let next = cur.deps.iter().next().unwrap().as_str();
                    if covered.contains(next) {
                        alias_covered = true;
                        break;
                    }
                    if !seen.insert(next) {
                        break;
                    }
                    match graph.targets.get(next) {
                        Some(next_node) => cur = next_node,
                        None => break,
                    }
                }
                if alias_covered {
                    continue;
                }
            }
            reasons.push(Reason::new(
                "no-tests",
                format!(
                    "{target} changed and is in scope, but no in-scope test target depends on it"
                ),
            ));
        }
    }

    let mut plan = full_plan(runner, Vec::new());
    plan.indexed = indexed;
    plan.steps.clear();
    if selected_labels.is_empty() {
        plan.mode = Mode::Nothing;
    } else {
        let mut argv = bazel_cfg.prefix.clone();
        argv.extend(selected_labels.iter().cloned());
        let argv_bytes: usize = argv.iter().map(|w| w.len() + 1).sum();
        if argv_bytes > MAX_ARGV_BYTES {
            reasons.push(Reason::new(
                "too-broad",
                "the selected Bazel target list exceeds the command-line budget",
            ));
        }
        plan.mode = Mode::Subset;
        plan.selected = selected_labels.len();
        plan.tests = selected_tests;
        plan.steps.push(Step::new(StepKind::Filtered, argv));
    }

    if plan.indexed > 0 && plan.mode == Mode::Subset {
        let share = plan.selected * 100 / plan.indexed;
        if share >= TOO_BROAD_PERCENT {
            reasons.push(Reason::new(
                "too-broad",
                format!(
                    "the subset reaches {share}% of indexed {}",
                    plural_noun(runner.kind.unit())
                ),
            ));
        }
    }
    reasons.sort_by(|a, b| (a.code, &a.message).cmp(&(b.code, &b.message)));
    reasons.dedup_by(|a, b| a.code == b.code && a.message == b.message);
    escalate(runner, plan, reasons, no_fallback)
}

// ---------------------------------------------------------------------------
// Scala (`sbt test`) Package & Type Reference Graph
// ---------------------------------------------------------------------------

fn is_sbt_test_file(file: &str) -> bool {
    (file.ends_with(".scala") || file.ends_with(".java")) && has_dir_segment(file, "src/test/")
}

const SCALA_DYNAMIC_MARKERS: &[&str] = &[
    "Class.forName(",
    "scala.reflect.runtime",
    "ServiceLoader",
    "@Component",
    "@Service",
    "@Repository",
    "@Controller",
    "@RestController",
    "@SpringBootApplication",
    "@Singleton",
    "@Named",
];

#[derive(Default)]
struct ScalaFileFacts {
    pkg: String,
    package_objects: BTreeSet<String>,
    wildcard_pkgs: BTreeSet<String>,
    imported_symbols: BTreeSet<(String, String)>,
    imported_aliases: HashMap<String, (String, String)>,
    declared: BTreeSet<String>,
    has_package_wide_export: bool,
    tokens: HashSet<String>,
    qualified: HashSet<(String, String)>,
}

/// Whether `imported_pkg` used inside a file declaring `dst_pkg` can resolve to
/// `target_pkg` (exact match, relative to any enclosing prefix of `dst_pkg`, or
/// suffix match for nested `package { ... }` scopes).
fn scala_pkg_matches(target_pkg: &str, imported_pkg: &str, dst_pkg: &str) -> bool {
    if imported_pkg.is_empty() {
        return target_pkg.is_empty();
    }
    if imported_pkg == target_pkg {
        return true;
    }
    if !dst_pkg.is_empty() {
        let mut prefix = dst_pkg;
        loop {
            if target_pkg.len() == prefix.len() + 1 + imported_pkg.len()
                && target_pkg.starts_with(prefix)
                && target_pkg.as_bytes()[prefix.len()] == b'.'
                && target_pkg.ends_with(imported_pkg)
            {
                return true;
            }
            match prefix.rsplit_once('.') {
                Some((parent, _)) => prefix = parent,
                None => break,
            }
        }
    }
    target_pkg.len() > imported_pkg.len()
        && target_pkg.ends_with(imported_pkg)
        && target_pkg.as_bytes()[target_pkg.len() - imported_pkg.len() - 1] == b'.'
}

struct ScalaTypeGraph {
    reverse: HashMap<String, Vec<String>>,
    dynamic: Vec<(String, usize, &'static str)>,
}

impl ScalaTypeGraph {
    fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut facts_by_file = BTreeMap::<String, ScalaFileFacts>::new();
        let mut dynamic = Vec::<(String, usize, &'static str)>::new();

        for file in index.files.keys() {
            if !(file.ends_with(".scala") || file.ends_with(".java")) {
                continue;
            }
            let Ok(path) = workspace.source_path(file) else {
                continue;
            };
            let Ok(text) = justless_core::text::read_regular_to_string(&path) else {
                continue;
            };
            let mut facts = ScalaFileFacts::default();
            let mut pkg_parts = Vec::<String>::new();
            let mut in_block_comment = false;

            for (idx, raw) in text.lines().enumerate() {
                let line_no = idx + 1;
                let cleaned = strip_c_like_line_comments(raw, &mut in_block_comment);
                let trimmed = cleaned.trim();
                if trimmed.is_empty() {
                    continue;
                }
                for &marker in SCALA_DYNAMIC_MARKERS {
                    if trimmed.contains(marker) {
                        dynamic.push((file.clone(), line_no, marker));
                    }
                }
                if let Some(rest) = trimmed.strip_prefix("package ") {
                    let rest = rest.trim();
                    if let Some(after_obj) = rest.strip_prefix("object ") {
                        facts.has_package_wide_export = true;
                        let name: String = after_obj
                            .trim_start()
                            .chars()
                            .take_while(|c| is_ident(*c))
                            .collect();
                        if !name.is_empty() {
                            facts.declared.insert(name.clone());
                            facts.package_objects.insert(name);
                        }
                    } else {
                        let seg = rest.split([';', '{']).next().unwrap_or("").trim();
                        if !seg.is_empty() {
                            pkg_parts.push(seg.to_owned());
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("import ") {
                    parse_scala_import(rest.trim_end_matches(';').trim(), &mut facts);
                    continue;
                }
                // Detect top-level Scala `implicit` / `given` / `extension` definitions
                // that can be resolved without explicit naming by consumers in the same
                // package or wildcard importers.
                let words: Vec<&str> = trimmed.split_whitespace().collect();
                if words
                    .first()
                    .is_some_and(|w| matches!(*w, "implicit" | "given" | "extension"))
                    || (words.len() >= 2
                        && matches!(words[0], "private" | "protected" | "final" | "sealed")
                        && matches!(words[1], "implicit" | "given"))
                {
                    facts.has_package_wide_export = true;
                }
                // Scan declarations in case grammar skipped any (e.g., `case object`, `enum`, `given`).
                for (i, w) in words.iter().enumerate() {
                    if matches!(*w, "class" | "object" | "trait" | "enum" | "interface")
                        && let Some(next) = words.get(i + 1)
                    {
                        let ident: String = next.chars().take_while(|c| is_ident(*c)).collect();
                        if !ident.is_empty() {
                            facts.declared.insert(ident);
                        }
                    }
                }
                scan_scala_tokens(trimmed, &mut facts);
            }
            facts.pkg = pkg_parts.join(".");
            // Add indexed definitions declared in this file.
            for def in &index.definitions {
                if def.location.file == *file
                    && !matches!(def.kind.as_str(), "file" | "module" | "import")
                {
                    let local = name(def);
                    let outer = local.split("::").next().unwrap_or(local);
                    if !outer.is_empty() && outer.chars().all(is_ident) {
                        facts.declared.insert(outer.to_owned());
                    }
                }
            }
            facts_by_file.insert(file.clone(), facts);
        }

        let mut reverse = HashMap::<String, Vec<String>>::new();
        let files: Vec<(&String, &ScalaFileFacts)> = facts_by_file.iter().collect();
        for &(src_file, src) in &files {
            if src.declared.is_empty() && !src.has_package_wide_export {
                continue;
            }
            for &(dst_file, dst) in &files {
                if src_file == dst_file {
                    continue;
                }
                let same_pkg = !src.pkg.is_empty() && dst.pkg == src.pkg;
                let wildcard_visible = !src.pkg.is_empty()
                    && (dst.wildcard_pkgs.contains(&src.pkg)
                        || dst
                            .wildcard_pkgs
                            .iter()
                            .any(|w| scala_pkg_matches(&src.pkg, w, &dst.pkg)));
                let pkg_obj_visible = src.package_objects.iter().any(|po| {
                    let po_pkg = if src.pkg.is_empty() {
                        po.clone()
                    } else {
                        format!("{}.{po}", src.pkg)
                    };
                    dst.pkg == po_pkg
                        || dst
                            .wildcard_pkgs
                            .iter()
                            .any(|w| scala_pkg_matches(&po_pkg, w, &dst.pkg))
                });
                let mut linked = (src.has_package_wide_export && (same_pkg || wildcard_visible))
                    || pkg_obj_visible;
                if !linked {
                    for sym in &src.declared {
                        let obj_pkg = if src.pkg.is_empty() {
                            sym.clone()
                        } else {
                            format!("{}.{sym}", src.pkg)
                        };
                        let obj_wildcard = dst.wildcard_pkgs.contains(&obj_pkg)
                            || dst
                                .wildcard_pkgs
                                .iter()
                                .any(|w| scala_pkg_matches(&obj_pkg, w, &dst.pkg));
                        if obj_wildcard {
                            linked = true;
                            break;
                        }
                        if dst.tokens.contains(sym) {
                            let direct_import = dst
                                .imported_symbols
                                .contains(&(src.pkg.clone(), sym.clone()))
                                || dst.imported_symbols.iter().any(|(imp_pkg, imp_sym)| {
                                    imp_sym == sym && scala_pkg_matches(&src.pkg, imp_pkg, &dst.pkg)
                                });
                            let qualified_hit = !src.pkg.is_empty()
                                && (dst.qualified.contains(&(src.pkg.clone(), sym.clone()))
                                    || dst.qualified.iter().any(|(q_pkg, q_sym)| {
                                        q_sym == sym && scala_pkg_matches(&src.pkg, q_pkg, &dst.pkg)
                                    }));
                            if same_pkg
                                || wildcard_visible
                                || direct_import
                                || qualified_hit
                                || src.pkg.is_empty()
                            {
                                linked = true;
                                break;
                            }
                        }
                        if dst.imported_aliases.iter().any(|(alias, (pkg, orig))| {
                            orig == sym
                                && scala_pkg_matches(&src.pkg, pkg, &dst.pkg)
                                && dst.tokens.contains(alias)
                        }) {
                            linked = true;
                            break;
                        }
                    }
                }
                if linked {
                    reverse
                        .entry(src_file.clone())
                        .or_default()
                        .push(dst_file.clone());
                }
            }
        }
        for list in reverse.values_mut() {
            list.sort_unstable();
            list.dedup();
        }
        Self { reverse, dynamic }
    }

    fn reach_from(&self, starts: &[String]) -> (BTreeSet<String>, Vec<(String, String)>) {
        let mut visited = BTreeSet::<String>::new();
        let mut queue = VecDeque::<(String, Vec<String>)>::new();
        for start in starts {
            if visited.insert(start.clone()) {
                queue.push_back((start.clone(), vec![start.clone()]));
            }
        }
        let mut test_hits = BTreeMap::<String, String>::new();
        while let Some((cur, chain)) = queue.pop_front() {
            if let Some(nexts) = self.reverse.get(&cur) {
                for next in nexts {
                    if visited.insert(next.clone()) {
                        let mut next_chain = chain.clone();
                        next_chain.push(next.clone());
                        if is_sbt_test_file(next) {
                            test_hits.entry(next.clone()).or_insert_with(|| {
                                format!("Scala/JVM reference chain {}", next_chain.join(" <- "))
                            });
                        }
                        queue.push_back((next.clone(), next_chain));
                    }
                }
            }
        }
        (visited, test_hits.into_iter().collect())
    }
}

fn strip_c_like_line_comments(line: &str, in_block_comment: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_str: Option<u8> = None;
    while i < bytes.len() {
        if *in_block_comment {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                *in_block_comment = false;
                i += 2;
                out.push(' ');
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                let ch = line[i + 1..].chars().next().unwrap_or(' ');
                i += 1 + ch.len_utf8();
                continue;
            }
            if bytes[i] == q {
                in_str = None;
            }
            out.push(' ');
            let ch = line[i..].chars().next().unwrap_or(' ');
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            *in_block_comment = true;
            i += 2;
            out.push(' ');
            continue;
        }
        if bytes[i] == b'"' {
            in_str = Some(b'"');
            out.push(' ');
            i += 1;
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn split_scala_import_clauses(spec: &str) -> Vec<&str> {
    let mut clauses = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in spec.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let part = spec[start..idx].trim();
                if !part.is_empty() {
                    clauses.push(part);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = spec[start..].trim();
    if !tail.is_empty() {
        clauses.push(tail);
    }
    clauses
}

fn record_scala_import_prefixes(path: &str, facts: &mut ScalaFileFacts) {
    let parts: Vec<&str> = path
        .split('.')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    for (idx, &seg) in parts.iter().enumerate() {
        facts.tokens.insert(seg.to_owned());
        if idx > 0 {
            let prefix = parts[..idx].join(".");
            facts
                .imported_symbols
                .insert((prefix.clone(), seg.to_owned()));
            facts.qualified.insert((prefix, seg.to_owned()));
        }
    }
}

fn is_scala_wildcard_selector(item: &str) -> bool {
    item == "_" || item == "*" || item == "given" || item.starts_with("given ")
}

fn parse_scala_import(spec: &str, facts: &mut ScalaFileFacts) {
    for raw_clause in split_scala_import_clauses(spec) {
        let clause = raw_clause
            .strip_prefix("static ")
            .unwrap_or(raw_clause)
            .trim();
        let clause = clause.strip_prefix("_root_.").unwrap_or(clause).trim();
        if clause.is_empty() {
            continue;
        }
        if let Some((prefix, group)) = clause.split_once('{') {
            let pkg = prefix.trim().trim_end_matches('.').to_owned();
            record_scala_import_prefixes(&pkg, facts);
            let inner = group.split('}').next().unwrap_or("");
            for item in inner.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if is_scala_wildcard_selector(item) {
                    if !pkg.is_empty() {
                        facts.wildcard_pkgs.insert(pkg.clone());
                    }
                    continue;
                }
                if let Some((orig, alias)) =
                    item.split_once("=>").or_else(|| item.split_once(" as "))
                {
                    let orig = orig.trim();
                    let alias = alias.trim();
                    if alias != "_" && !orig.is_empty() && !alias.is_empty() {
                        facts
                            .imported_aliases
                            .insert(alias.to_owned(), (pkg.clone(), orig.to_owned()));
                    }
                } else {
                    facts
                        .imported_symbols
                        .insert((pkg.clone(), item.to_owned()));
                    facts.tokens.insert(item.to_owned());
                }
            }
            continue;
        }
        // Single import: `com.acme.Tax`, `com.acme._`, `com.acme.*`, `com.acme.Tax as T`,
        // `com.acme.billing.Tax.vat`, `com.acme.billing.Implicits._`, `billing.Tax`.
        let (path_part, alias_part) = clause
            .split_once(" as ")
            .map_or((clause, None), |(p, a)| (p.trim(), Some(a.trim())));
        if let Some((pkg, last)) = path_part.rsplit_once('.') {
            let pkg = pkg.trim();
            let last = last.trim();
            record_scala_import_prefixes(pkg, facts);
            if is_scala_wildcard_selector(last) {
                if !pkg.is_empty() {
                    facts.wildcard_pkgs.insert(pkg.to_owned());
                }
            } else if let Some(alias) = alias_part {
                if alias != "_" && !alias.is_empty() {
                    facts
                        .imported_aliases
                        .insert(alias.to_owned(), (pkg.to_owned(), last.to_owned()));
                }
            } else if !last.is_empty() {
                facts
                    .imported_symbols
                    .insert((pkg.to_owned(), last.to_owned()));
                facts.tokens.insert(last.to_owned());
            }
        } else if !path_part.is_empty() {
            if let Some(alias) = alias_part {
                if alias != "_" && !alias.is_empty() {
                    facts
                        .imported_aliases
                        .insert(alias.to_owned(), (String::new(), path_part.to_owned()));
                }
            } else {
                facts.tokens.insert(path_part.to_owned());
            }
        }
    }
}

fn scan_scala_tokens(line: &str, facts: &mut ScalaFileFacts) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
        {
            i += 1;
        }
        let chunk = line[start..i].trim_matches('.');
        if chunk.is_empty() {
            continue;
        }
        let parts: Vec<&str> = chunk.split('.').filter(|p| !p.is_empty()).collect();
        for (idx, &part) in parts.iter().enumerate() {
            facts.tokens.insert(part.to_owned());
            if idx > 0 {
                let prefix = parts[..idx].join(".");
                facts.qualified.insert((prefix, part.to_owned()));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CMake / CTest (`ctest`) Zero-Dependency Graph & Planner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CmakeCommand {
    name: String,
    args: Vec<String>,
    line: usize,
}

fn parse_cmake_commands(src: &str) -> Result<Vec<CmakeCommand>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut commands = Vec::new();

    let skip_bracket = |bytes: &[u8], i: &mut usize, line: &mut usize| -> Option<String> {
        if bytes.get(*i) != Some(&b'[') {
            return None;
        }
        let mut eq = 0usize;
        let mut k = *i + 1;
        while k < bytes.len() && bytes[k] == b'=' {
            eq += 1;
            k += 1;
        }
        if bytes.get(k) != Some(&b'[') {
            return None;
        }
        k += 1;
        let content_start = k;
        while k < bytes.len() {
            if bytes[k] == b'\n' {
                *line += 1;
            }
            if bytes[k] == b']' {
                let mut m = k + 1;
                let mut closed_eq = 0;
                while m < bytes.len() && bytes[m] == b'=' && closed_eq < eq {
                    closed_eq += 1;
                    m += 1;
                }
                if closed_eq == eq && bytes.get(m) == Some(&b']') {
                    let text = String::from_utf8_lossy(&bytes[content_start..k]).into_owned();
                    *i = m + 1;
                    return Some(text);
                }
            }
            k += 1;
        }
        *i = bytes.len();
        Some(String::new())
    };

    while i < len {
        match bytes[i] {
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'#' => {
                i += 1;
                if bytes.get(i) == Some(&b'[') && skip_bracket(bytes, &mut i, &mut line).is_some() {
                    continue;
                }
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                let cmd_line = line;
                let start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let name = src[start..i].to_ascii_lowercase();
                while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r') {
                    i += 1;
                }
                if bytes.get(i) != Some(&b'(') {
                    return Err(format!("expected '(' after `{name}` at line {cmd_line}"));
                }
                i += 1;
                let mut args = Vec::new();
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    match bytes[i] {
                        b' ' | b'\t' | b'\r' => i += 1,
                        b'\n' => {
                            line += 1;
                            i += 1;
                        }
                        b'#' => {
                            i += 1;
                            if bytes.get(i) == Some(&b'[')
                                && skip_bracket(bytes, &mut i, &mut line).is_some()
                            {
                                continue;
                            }
                            while i < len && bytes[i] != b'\n' {
                                i += 1;
                            }
                        }
                        b'(' => {
                            depth += 1;
                            i += 1;
                        }
                        b')' => {
                            depth -= 1;
                            i += 1;
                        }
                        b'"' => {
                            i += 1;
                            let mut val = String::new();
                            let mut closed = false;
                            while i < len {
                                match bytes[i] {
                                    b'\\' if i + 1 < len => {
                                        i += 1;
                                        match bytes[i] {
                                            b'n' => {
                                                val.push('\n');
                                                i += 1;
                                            }
                                            b't' => {
                                                val.push('\t');
                                                i += 1;
                                            }
                                            b'r' => {
                                                val.push('\r');
                                                i += 1;
                                            }
                                            b'\n' => {
                                                line += 1;
                                                i += 1;
                                            }
                                            _ => {
                                                let ch = src[i..].chars().next().unwrap_or(' ');
                                                val.push(ch);
                                                i += ch.len_utf8();
                                            }
                                        }
                                    }
                                    b'"' => {
                                        i += 1;
                                        closed = true;
                                        break;
                                    }
                                    b'\n' => {
                                        line += 1;
                                        val.push('\n');
                                        i += 1;
                                    }
                                    _ => {
                                        let ch = src[i..].chars().next().unwrap_or(' ');
                                        val.push(ch);
                                        i += ch.len_utf8();
                                    }
                                }
                            }
                            if !closed {
                                return Err(format!(
                                    "unterminated string in `{name}` at line {cmd_line}"
                                ));
                            }
                            args.push(val);
                        }
                        b'[' if bytes.get(i + 1).is_some_and(|b| matches!(b, b'[' | b'=')) => {
                            if let Some(val) = skip_bracket(bytes, &mut i, &mut line) {
                                args.push(val);
                            } else {
                                i += 1;
                            }
                        }
                        _ => {
                            let mut val = String::new();
                            let mut nested = 0usize;
                            while i < len {
                                let b = bytes[i];
                                if nested == 0
                                    && matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'#' | b')')
                                {
                                    break;
                                }
                                if b == b'\\' && i + 1 < len {
                                    i += 1;
                                    let ch = src[i..].chars().next().unwrap_or(' ');
                                    if ch == '\n' {
                                        line += 1;
                                    } else {
                                        val.push(ch);
                                    }
                                    i += ch.len_utf8();
                                    continue;
                                }
                                if b == b'(' {
                                    nested += 1;
                                } else if b == b')' {
                                    nested = nested.saturating_sub(1);
                                }
                                let ch = src[i..].chars().next().unwrap_or(' ');
                                val.push(ch);
                                i += ch.len_utf8();
                            }
                            if !val.is_empty() {
                                args.push(val);
                            }
                        }
                    }
                }
                if depth != 0 {
                    return Err(format!("unclosed '(' in `{name}` at line {cmd_line}"));
                }
                commands.push(CmakeCommand {
                    name,
                    args,
                    line: cmd_line,
                });
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or(' ');
                return Err(format!(
                    "unexpected character '{ch}' in CMakeLists.txt at line {line}"
                ));
            }
        }
    }
    Ok(commands)
}

/// Sentinel prefix attached by `CMakeWorkspaceGraph::expand_arg` to paths
/// expanded from `${CMAKE_SOURCE_DIR}`, `${PROJECT_SOURCE_DIR}`,
/// `${CMAKE_CURRENT_SOURCE_DIR}`, and `${CMAKE_CURRENT_LIST_DIR}` so
/// `resolve_cmake_path` always anchors them to the workspace root rather than
/// re-prepending `cur_dir`.
const CMAKE_ROOT_ANCHOR: &str = "\x1f";

fn strip_cmake_anchor(raw: &str) -> String {
    raw.replace(CMAKE_ROOT_ANCHOR, "")
}

#[derive(Default)]
struct CmakeTarget {
    name: String,
    is_executable: bool,
    raw_deps: Vec<String>,
    deps: BTreeSet<String>,
    private_includes: Vec<String>,
    public_includes: Vec<String>,
}

struct CtestEntry {
    name: String,
    command_target: String,
    explicit_target_refs: Vec<String>,
    plain_args: Vec<String>,
    extra_targets: Vec<String>,
    cmake_file: String,
}

#[derive(Clone)]
struct CmakeDirCtx {
    cur_dir: String,
    project_dir: String,
    vars: BTreeMap<String, Vec<String>>,
    poisoned: BTreeSet<String>,
    dir_includes: Vec<String>,
}

struct CMakeWorkspaceGraph {
    targets: BTreeMap<String, CmakeTarget>,
    aliases: BTreeMap<String, String>,
    /// Workspace-relative file path -> set of CMake targets listing it as a source.
    file_owners: BTreeMap<String, BTreeSet<String>>,
    /// Workspace-relative header path -> set of C/C++ files that `#include` it.
    include_rev: BTreeMap<String, BTreeSet<String>>,
    /// Unresolved `#include` directives `(includer, line, raw_header_path)`.
    unresolved_includes: Vec<(String, usize, String)>,
    /// Macro/dynamic `#include` directives `(includer, line)`.
    dynamic_includes: Vec<(String, usize)>,
    /// Directory-level `include_directories` collected per CMakeLists directory.
    dir_includes: BTreeMap<String, Vec<String>>,
    tests: Vec<CtestEntry>,
    issues: Vec<Reason>,
}

impl CMakeWorkspaceGraph {
    fn build(workspace: &Workspace, index: &Index, runner: &Runner) -> Self {
        let mut graph = Self {
            targets: BTreeMap::new(),
            aliases: BTreeMap::new(),
            file_owners: BTreeMap::new(),
            include_rev: BTreeMap::new(),
            unresolved_includes: Vec::new(),
            dynamic_includes: Vec::new(),
            dir_includes: BTreeMap::new(),
            tests: Vec::new(),
            issues: Vec::new(),
        };
        let root_cmake = join_rel(&runner.root, "CMakeLists.txt");
        let mut visited_dirs = BTreeSet::new();
        let initial_ctx = CmakeDirCtx {
            cur_dir: runner.root.clone(),
            project_dir: runner.root.clone(),
            vars: BTreeMap::new(),
            poisoned: BTreeSet::new(),
            dir_includes: Vec::new(),
        };
        let _ = graph.parse_dir(
            workspace,
            runner,
            &root_cmake,
            initial_ctx,
            &mut visited_dirs,
            0,
        );

        // Resolve aliases and wire internal target dependency edges.
        let aliases = graph.aliases.clone();
        let resolve_alias = |raw: &str| -> String {
            let mut cur = raw;
            let mut seen = BTreeSet::new();
            while seen.insert(cur) {
                match aliases.get(cur) {
                    Some(real) => cur = real.as_str(),
                    None => break,
                }
            }
            cur.to_owned()
        };
        let target_names: BTreeSet<String> = graph.targets.keys().cloned().collect();
        for target in graph.targets.values_mut() {
            let raw_deps = std::mem::take(&mut target.raw_deps);
            for dep in raw_deps {
                let resolved = resolve_alias(&dep);
                if target_names.contains(&resolved) && resolved != target.name {
                    target.deps.insert(resolved);
                }
            }
        }
        for test in &mut graph.tests {
            let resolved = resolve_alias(&test.command_target);
            if target_names.contains(&resolved) {
                test.command_target = resolved;
            } else {
                graph.issues.push(Reason::new(
                    "cmake-dynamic",
                    format!(
                        "{}: add_test({}) runs `{}` which is not a static CMake target",
                        test.cmake_file,
                        test.name,
                        strip_cmake_anchor(&test.command_target)
                    ),
                ));
            }
            let mut extra = BTreeSet::new();
            for raw_ref in std::mem::take(&mut test.explicit_target_refs) {
                let resolved_ref = resolve_alias(&raw_ref);
                if target_names.contains(&resolved_ref) {
                    extra.insert(resolved_ref);
                } else {
                    graph.issues.push(Reason::new(
                        "cmake-dynamic",
                        format!(
                            "{}: add_test({}) references target `{}` which is not a static CMake target",
                            test.cmake_file,
                            test.name,
                            strip_cmake_anchor(&raw_ref)
                        ),
                    ));
                }
            }
            for raw_arg in std::mem::take(&mut test.plain_args) {
                let resolved_arg = resolve_alias(&raw_arg);
                if target_names.contains(&resolved_arg) {
                    extra.insert(resolved_arg);
                }
            }
            test.extra_targets = extra.into_iter().collect();
        }
        if graph.tests.is_empty() && graph.issues.is_empty() {
            graph.issues.push(Reason::new(
                "cmake-dynamic",
                format!(
                    "{root_cmake} defines no static add_test(...) entries that can be mapped safely"
                ),
            ));
        }

        graph.build_include_graph(workspace, index, runner);
        graph
    }

    fn resolve_cmake_path(&self, runner: &Runner, cur_dir: &str, raw: &str) -> Option<String> {
        let raw = raw.replace('\\', "/");
        let joined = if let Some(anchored) = raw.strip_prefix(CMAKE_ROOT_ANCHOR) {
            if anchored.starts_with('/') || anchored.contains(CMAKE_ROOT_ANCHOR) {
                return None;
            }
            anchored.to_owned()
        } else if raw.starts_with('/') || raw.contains(CMAKE_ROOT_ANCHOR) {
            return None;
        } else {
            join_rel(cur_dir, &raw)
        };
        let norm = normalize_rel_path(Path::new(&joined))?;
        under(&norm, &runner.root).then_some(norm)
    }

    fn expand_arg(
        arg: &str,
        ctx: &CmakeDirCtx,
        root: &str,
        depth: usize,
    ) -> Result<Vec<String>, String> {
        if depth > 8 {
            return Err(format!(
                "recursive CMake variable expansion in `{}`",
                strip_cmake_anchor(arg)
            ));
        }
        if !arg.contains("${") {
            return Ok(vec![arg.to_owned()]);
        }
        // If the entire argument is `${VAR}` and `VAR` holds a list, expand to all items.
        if let Some(var) = arg.strip_prefix("${").and_then(|s| s.strip_suffix('}'))
            && !var.contains(['$', '{', '}'])
            && let Some(values) = ctx.vars.get(var)
        {
            let mut out = Vec::new();
            for item in values {
                out.extend(Self::expand_arg(item, ctx, root, depth + 1)?);
            }
            return Ok(out);
        }
        let mut out = String::new();
        let mut rest = arg;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                return Err(format!(
                    "unclosed variable reference in `{}`",
                    strip_cmake_anchor(arg)
                ));
            };
            let var = &after[..end];
            if var.contains("${") {
                return Err(format!(
                    "nested variable reference in `{}`",
                    strip_cmake_anchor(arg)
                ));
            }
            let val = match var {
                "CMAKE_CURRENT_SOURCE_DIR" | "CMAKE_CURRENT_LIST_DIR" => {
                    if ctx.cur_dir.is_empty() {
                        format!("{CMAKE_ROOT_ANCHOR}.")
                    } else {
                        format!("{CMAKE_ROOT_ANCHOR}{}", ctx.cur_dir)
                    }
                }
                "CMAKE_SOURCE_DIR" => {
                    if root.is_empty() {
                        format!("{CMAKE_ROOT_ANCHOR}.")
                    } else {
                        format!("{CMAKE_ROOT_ANCHOR}{root}")
                    }
                }
                "PROJECT_SOURCE_DIR" => {
                    if ctx.project_dir.is_empty() {
                        format!("{CMAKE_ROOT_ANCHOR}.")
                    } else {
                        format!("{CMAKE_ROOT_ANCHOR}{}", ctx.project_dir)
                    }
                }
                _ if ctx.poisoned.contains(var) => {
                    return Err(format!(
                        "CMake variable `${{{var}}}` is modified dynamically"
                    ));
                }
                _ => match ctx.vars.get(var) {
                    Some(list) if list.len() == 1 => list[0].clone(),
                    Some(list) if !list.is_empty() => list.join(";"),
                    _ => return Err(format!("unresolved CMake variable `${{{var}}}`")),
                },
            };
            out.push_str(&val);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        if out.contains("${") {
            return Self::expand_arg(&out, ctx, root, depth + 1);
        }
        Ok(vec![out])
    }

    fn expand_args(args: &[String], ctx: &CmakeDirCtx, root: &str) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for arg in args {
            out.extend(Self::expand_arg(arg, ctx, root, 0)?);
        }
        Ok(out)
    }

    fn parse_dir(
        &mut self,
        workspace: &Workspace,
        runner: &Runner,
        cmake_file: &str,
        mut ctx: CmakeDirCtx,
        visited_dirs: &mut BTreeSet<String>,
        depth: usize,
    ) -> BTreeSet<String> {
        let mut parent_poisoned = BTreeSet::new();
        if depth > 32 || !visited_dirs.insert(ctx.cur_dir.clone()) {
            return parent_poisoned;
        }
        let text = match workspace
            .source_path(cmake_file)
            .ok()
            .and_then(|p| justless_core::text::read_regular_to_string(&p).ok())
        {
            Some(text) => text,
            None => {
                self.issues.push(Reason::new(
                    "cmake-parse",
                    format!("{cmake_file} could not be read"),
                ));
                return parent_poisoned;
            }
        };
        let commands = match parse_cmake_commands(&text) {
            Ok(cmds) => cmds,
            Err(err) => {
                self.issues
                    .push(Reason::new("cmake-parse", format!("{cmake_file}: {err}")));
                return parent_poisoned;
            }
        };

        let mut opaque_depth = 0usize; // foreach / while / macro / function
        let mut cond_stack = Vec::<bool>::new(); // true = guarded (non-BUILD_TESTING) if

        let is_dynamic_context =
            |opaque: usize, conds: &[bool]| -> bool { opaque > 0 || conds.iter().any(|&c| c) };
        let poison_var = |ctx: &mut CmakeDirCtx, var: &str| {
            ctx.vars.remove(var);
            ctx.poisoned.insert(var.to_owned());
        };

        for cmd in commands {
            match cmd.name.as_str() {
                "foreach" | "while" | "macro" | "function" => {
                    opaque_depth += 1;
                    continue;
                }
                "endforeach" | "endwhile" | "endmacro" | "endfunction" => {
                    opaque_depth = opaque_depth.saturating_sub(1);
                    continue;
                }
                "if" => {
                    let allow = matches!(
                        cmd.args.as_slice(),
                        [single]
                            if single.eq_ignore_ascii_case("BUILD_TESTING")
                                || single.eq_ignore_ascii_case("ENABLE_TESTING")
                    );
                    cond_stack.push(!allow);
                    continue;
                }
                "elseif" | "else" => {
                    if let Some(last) = cond_stack.last_mut() {
                        *last = true;
                    }
                    continue;
                }
                "endif" => {
                    cond_stack.pop();
                    continue;
                }
                "project" => {
                    ctx.project_dir = ctx.cur_dir.clone();
                }
                "set" => {
                    let Some(var) = cmd.args.first() else {
                        continue;
                    };
                    if var.contains("${") {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} sets a dynamic variable name `{var}`",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let has_parent_scope = cmd.args.iter().any(|a| a == "PARENT_SCOPE");
                    let has_cache = cmd.args.iter().any(|a| a == "CACHE");
                    if has_parent_scope {
                        parent_poisoned.insert(var.clone());
                    }
                    if is_dynamic_context(opaque_depth, &cond_stack)
                        || has_parent_scope
                        || has_cache
                    {
                        poison_var(&mut ctx, var);
                        continue;
                    }
                    match Self::expand_args(&cmd.args[1..], &ctx, &runner.root) {
                        Ok(vals) => {
                            ctx.poisoned.remove(var);
                            ctx.vars.insert(var.clone(), vals);
                        }
                        Err(_) => {
                            poison_var(&mut ctx, var);
                        }
                    }
                }
                "unset" | "option" => {
                    let Some(var) = cmd.args.first() else {
                        continue;
                    };
                    if var.contains("${") {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} calls {} on dynamic variable name `{var}`",
                                cmd.line, cmd.name
                            ),
                        ));
                        continue;
                    }
                    if cmd.args.iter().any(|a| a == "PARENT_SCOPE") {
                        parent_poisoned.insert(var.clone());
                    }
                    poison_var(&mut ctx, var);
                }
                "list" => {
                    if cmd.args.len() < 2 {
                        continue;
                    }
                    let subcmd = cmd.args[0].to_ascii_uppercase();
                    if subcmd == "APPEND" && cmd.args.len() >= 3 {
                        let var = &cmd.args[1];
                        if var.contains("${") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} appends to dynamic list variable `{var}`",
                                    cmd.line
                                ),
                            ));
                            continue;
                        }
                        if is_dynamic_context(opaque_depth, &cond_stack)
                            || ctx.poisoned.contains(var)
                        {
                            poison_var(&mut ctx, var);
                            continue;
                        }
                        match Self::expand_args(&cmd.args[2..], &ctx, &runner.root) {
                            Ok(vals) => {
                                ctx.vars.entry(var.clone()).or_default().extend(vals);
                            }
                            Err(_) => {
                                poison_var(&mut ctx, var);
                            }
                        }
                    } else if matches!(
                        subcmd.as_str(),
                        "LENGTH" | "GET" | "JOIN" | "SUBLIST" | "FIND"
                    ) {
                        if let Some(out_var) = cmd.args.last() {
                            if out_var.contains("${") {
                                self.issues.push(Reason::new(
                                    "cmake-dynamic",
                                    format!(
                                        "{cmake_file}:{} writes list({subcmd}) output to dynamic variable `{out_var}`",
                                        cmd.line
                                    ),
                                ));
                            } else {
                                poison_var(&mut ctx, out_var);
                            }
                        }
                    } else if matches!(subcmd.as_str(), "POP_BACK" | "POP_FRONT") {
                        for var in &cmd.args[1..] {
                            if var.contains("${") {
                                self.issues.push(Reason::new(
                                    "cmake-dynamic",
                                    format!(
                                        "{cmake_file}:{} mutates dynamic list variable `{var}`",
                                        cmd.line
                                    ),
                                ));
                            } else {
                                poison_var(&mut ctx, var);
                            }
                        }
                    } else {
                        let var = &cmd.args[1];
                        if var.contains("${") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} mutates dynamic list variable `{var}` via list({subcmd})",
                                    cmd.line
                                ),
                            ));
                        } else {
                            poison_var(&mut ctx, var);
                        }
                    }
                }
                "link_libraries" | "target_precompile_headers" => {
                    self.issues.push(Reason::new(
                        "cmake-dynamic",
                        format!(
                            "{cmake_file}:{} uses {}(...), which adds implicit target or header dependencies that cannot be verified statically",
                            cmd.line, cmd.name
                        ),
                    ));
                }
                "file" => {
                    if cmd.args.first().is_some_and(|a| {
                        a.eq_ignore_ascii_case("GLOB") || a.eq_ignore_ascii_case("GLOB_RECURSE")
                    }) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} uses file({}), so target sources cannot be verified statically",
                                cmd.line, cmd.args[0]
                            ),
                        ));
                    }
                }
                "include" => {
                    let Some(first) = cmd.args.first() else {
                        continue;
                    };
                    let safe_std = matches!(
                        first.as_str(),
                        "CTest"
                            | "GNUInstallDirs"
                            | "CheckCCompilerFlag"
                            | "CheckCXXCompilerFlag"
                            | "CheckIncludeFile"
                            | "CheckSymbolExists"
                            | "CMakePackageConfigHelpers"
                            | "GoogleTest"
                            | "Catch"
                            | "doctest"
                    );
                    if !safe_std {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} includes `{first}`, which may define targets or tests dynamically",
                                cmd.line
                            ),
                        ));
                    }
                }
                "gtest_discover_tests"
                | "gtest_add_tests"
                | "catch_discover_tests"
                | "doctest_discover_tests" => {
                    self.issues.push(Reason::new(
                        "cmake-dynamic",
                        format!(
                            "{cmake_file}:{} uses {}(...) for dynamic test discovery",
                            cmd.line, cmd.name
                        ),
                    ));
                }
                "set_tests_properties" | "set_property" => {
                    if cmd.args.iter().any(|a| {
                        a.eq_ignore_ascii_case("DISABLED")
                            || a.to_ascii_uppercase().starts_with("FIXTURES_")
                    }) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} configures CTest DISABLED/FIXTURES properties that alter which tests run",
                                cmd.line
                            ),
                        ));
                    }
                }
                "include_directories" => {
                    if let Ok(expanded) = Self::expand_args(&cmd.args, &ctx, &runner.root) {
                        for arg in expanded {
                            if matches!(
                                arg.to_ascii_uppercase().as_str(),
                                "AFTER" | "BEFORE" | "SYSTEM"
                            ) {
                                continue;
                            }
                            if let Some(dir) = self.resolve_cmake_path(runner, &ctx.cur_dir, &arg)
                                && !ctx.dir_includes.contains(&dir)
                            {
                                ctx.dir_includes.push(dir);
                            }
                        }
                    }
                }
                "add_subdirectory" => {
                    if is_dynamic_context(opaque_depth, &cond_stack) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} calls add_subdirectory(...) inside dynamic control flow",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let Some(raw_dir) = cmd.args.first() else {
                        continue;
                    };
                    let sub = match Self::expand_arg(raw_dir, &ctx, &runner.root, 0) {
                        Ok(mut list) if list.len() == 1 => list.remove(0),
                        Ok(_) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} has dynamic add_subdirectory({raw_dir})",
                                    cmd.line
                                ),
                            ));
                            continue;
                        }
                        Err(err) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!("{cmake_file}:{}: {err}", cmd.line),
                            ));
                            continue;
                        }
                    };
                    let Some(sub_dir) = self.resolve_cmake_path(runner, &ctx.cur_dir, &sub) else {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} add_subdirectory({}) resolves outside the CMake root",
                                cmd.line,
                                strip_cmake_anchor(&sub)
                            ),
                        ));
                        continue;
                    };
                    let sub_cmake = join_rel(&sub_dir, "CMakeLists.txt");
                    let mut sub_ctx = ctx.clone();
                    sub_ctx.cur_dir = sub_dir;
                    let child_parent_poisoned = self.parse_dir(
                        workspace,
                        runner,
                        &sub_cmake,
                        sub_ctx,
                        visited_dirs,
                        depth + 1,
                    );
                    for var in child_parent_poisoned {
                        poison_var(&mut ctx, &var);
                    }
                }
                "add_library" | "add_executable" => {
                    let is_exe = cmd.name == "add_executable";
                    if is_dynamic_context(opaque_depth, &cond_stack) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} defines a target via {} inside dynamic control flow",
                                cmd.line, cmd.name
                            ),
                        ));
                        continue;
                    }
                    let expanded = match Self::expand_args(&cmd.args, &ctx, &runner.root) {
                        Ok(v) => v,
                        Err(err) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!("{cmake_file}:{}: {err}", cmd.line),
                            ));
                            continue;
                        }
                    };
                    let Some(name) = expanded.first() else {
                        continue;
                    };
                    if name.contains("$<") {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} uses generator expression in target name",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let rest = &expanded[1..];
                    if rest.len() >= 2 && rest[0].eq_ignore_ascii_case("ALIAS") {
                        self.aliases.insert(name.clone(), rest[1].clone());
                        continue;
                    }
                    if rest.iter().any(|a| a.eq_ignore_ascii_case("IMPORTED")) {
                        continue;
                    }
                    let entry = self
                        .targets
                        .entry(name.clone())
                        .or_insert_with(|| CmakeTarget {
                            name: name.clone(),
                            is_executable: is_exe,
                            ..CmakeTarget::default()
                        });
                    entry.is_executable |= is_exe;
                    for item in rest {
                        let upper = item.to_ascii_uppercase();
                        if matches!(
                            upper.as_str(),
                            "STATIC"
                                | "SHARED"
                                | "MODULE"
                                | "OBJECT"
                                | "INTERFACE"
                                | "EXCLUDE_FROM_ALL"
                                | "WIN32"
                                | "MACOSX_BUNDLE"
                        ) {
                            continue;
                        }
                        if item.contains("$<") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} uses generator expression `{item}` in target `{name}` sources",
                                    cmd.line
                                ),
                            ));
                            continue;
                        }
                        if let Some(ws_file) = self.resolve_cmake_path(runner, &ctx.cur_dir, item) {
                            self.file_owners
                                .entry(ws_file)
                                .or_default()
                                .insert(name.clone());
                        }
                    }
                }
                "target_sources" => {
                    if is_dynamic_context(opaque_depth, &cond_stack) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} calls target_sources(...) inside dynamic control flow",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let expanded = match Self::expand_args(&cmd.args, &ctx, &runner.root) {
                        Ok(v) => v,
                        Err(err) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!("{cmake_file}:{}: {err}", cmd.line),
                            ));
                            continue;
                        }
                    };
                    let Some(target) = expanded.first() else {
                        continue;
                    };
                    for item in &expanded[1..] {
                        let upper = item.to_ascii_uppercase();
                        if matches!(upper.as_str(), "PUBLIC" | "PRIVATE" | "INTERFACE") {
                            continue;
                        }
                        if upper == "FILE_SET" || item.contains("$<") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} uses `{item}` in target_sources({target})",
                                    cmd.line
                                ),
                            ));
                            break;
                        }
                        if let Some(ws_file) = self.resolve_cmake_path(runner, &ctx.cur_dir, item) {
                            self.file_owners
                                .entry(ws_file)
                                .or_default()
                                .insert(target.clone());
                        }
                    }
                }
                "target_link_libraries" | "add_dependencies" => {
                    if is_dynamic_context(opaque_depth, &cond_stack) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} calls {}(...) inside dynamic control flow",
                                cmd.line, cmd.name
                            ),
                        ));
                        continue;
                    }
                    let expanded = match Self::expand_args(&cmd.args, &ctx, &runner.root) {
                        Ok(v) => v,
                        Err(err) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!("{cmake_file}:{}: {err}", cmd.line),
                            ));
                            continue;
                        }
                    };
                    let Some(target_name) = expanded.first() else {
                        continue;
                    };
                    let entry =
                        self.targets
                            .entry(target_name.clone())
                            .or_insert_with(|| CmakeTarget {
                                name: target_name.clone(),
                                ..CmakeTarget::default()
                            });
                    for dep in &expanded[1..] {
                        let upper = dep.to_ascii_uppercase();
                        if matches!(
                            upper.as_str(),
                            "PUBLIC"
                                | "PRIVATE"
                                | "INTERFACE"
                                | "LINK_PUBLIC"
                                | "LINK_PRIVATE"
                                | "DEBUG"
                                | "OPTIMIZED"
                                | "GENERAL"
                        ) {
                            continue;
                        }
                        if dep.contains("$<") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} uses generator expression `{dep}` in {}({target_name})",
                                    cmd.line, cmd.name
                                ),
                            ));
                            continue;
                        }
                        entry.raw_deps.push(dep.clone());
                    }
                }
                "target_include_directories" => {
                    let Ok(expanded) = Self::expand_args(&cmd.args, &ctx, &runner.root) else {
                        continue;
                    };
                    let Some(target_name) = expanded.first() else {
                        continue;
                    };
                    let mut is_public = false;
                    let mut dirs_to_add = Vec::<(bool, String)>::new();
                    for item in &expanded[1..] {
                        match item.to_ascii_uppercase().as_str() {
                            "SYSTEM" | "AFTER" | "BEFORE" => continue,
                            "PRIVATE" => {
                                is_public = false;
                                continue;
                            }
                            "PUBLIC" | "INTERFACE" => {
                                is_public = true;
                                continue;
                            }
                            _ => {}
                        }
                        let cleaned = if let Some(inner) = item
                            .strip_prefix("$<BUILD_INTERFACE:")
                            .and_then(|s| s.strip_suffix('>'))
                        {
                            inner
                        } else if item.contains("$<") {
                            continue;
                        } else {
                            item.as_str()
                        };
                        if let Some(dir) = self.resolve_cmake_path(runner, &ctx.cur_dir, cleaned) {
                            dirs_to_add.push((is_public, dir));
                        }
                    }
                    let entry =
                        self.targets
                            .entry(target_name.clone())
                            .or_insert_with(|| CmakeTarget {
                                name: target_name.clone(),
                                ..CmakeTarget::default()
                            });
                    for (pub_vis, dir) in dirs_to_add {
                        let bucket = if pub_vis {
                            &mut entry.public_includes
                        } else {
                            &mut entry.private_includes
                        };
                        if !bucket.contains(&dir) {
                            bucket.push(dir);
                        }
                    }
                }
                "add_test" => {
                    if is_dynamic_context(opaque_depth, &cond_stack) {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} registers add_test(...) inside dynamic control flow",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let expanded = match Self::expand_args(&cmd.args, &ctx, &runner.root) {
                        Ok(v) => v,
                        Err(err) => {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!("{cmake_file}:{}: {err}", cmd.line),
                            ));
                            continue;
                        }
                    };
                    if expanded.is_empty() {
                        continue;
                    }
                    let (test_name, raw_cmd, cmd_args) = if expanded[0].eq_ignore_ascii_case("NAME")
                    {
                        let Some(name) = expanded.get(1).cloned() else {
                            continue;
                        };
                        let mut cmd_target = None;
                        let mut cmd_args = Vec::new();
                        let mut in_command = false;
                        let mut k = 2usize;
                        while k < expanded.len() {
                            match expanded[k].to_ascii_uppercase().as_str() {
                                "CONFIGURATIONS" => {
                                    in_command = false;
                                    self.issues.push(Reason::new(
                                        "cmake-dynamic",
                                        format!(
                                            "{cmake_file}:{} add_test({name}) uses CONFIGURATIONS filter",
                                            cmd.line
                                        ),
                                    ));
                                    k += 1;
                                }
                                "WORKING_DIRECTORY" => {
                                    in_command = false;
                                    k += 2;
                                }
                                "COMMAND_EXPAND_LISTS" => {
                                    in_command = false;
                                    k += 1;
                                }
                                "COMMAND" => {
                                    cmd_target = expanded.get(k + 1).cloned();
                                    in_command = true;
                                    k += 2;
                                }
                                _ => {
                                    if in_command {
                                        cmd_args.push(expanded[k].clone());
                                    }
                                    k += 1;
                                }
                            }
                        }
                        let Some(cmd_target) = cmd_target else {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} add_test({name}) has no static COMMAND",
                                    cmd.line
                                ),
                            ));
                            continue;
                        };
                        (name, cmd_target, cmd_args)
                    } else if expanded.len() >= 2 {
                        (
                            expanded[0].clone(),
                            expanded[1].clone(),
                            expanded[2..].to_vec(),
                        )
                    } else {
                        continue;
                    };
                    if test_name.contains("$<") {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} add_test uses generator expression in test name",
                                cmd.line
                            ),
                        ));
                        continue;
                    }
                    let command_target = if let Some(inner) = raw_cmd
                        .strip_prefix("$<TARGET_FILE:")
                        .and_then(|s| s.strip_suffix('>'))
                        .filter(|inner| !inner.is_empty() && !inner.contains(['$', '<', '>']))
                    {
                        inner.to_owned()
                    } else if raw_cmd.contains("$<") {
                        self.issues.push(Reason::new(
                            "cmake-dynamic",
                            format!(
                                "{cmake_file}:{} add_test({test_name}) uses generator expression `{}`",
                                cmd.line,
                                strip_cmake_anchor(&raw_cmd)
                            ),
                        ));
                        continue;
                    } else {
                        raw_cmd
                    };
                    let mut explicit_target_refs = Vec::new();
                    let mut plain_args = Vec::new();
                    for arg in cmd_args {
                        if let Some(inner) = arg
                            .strip_prefix("$<TARGET_FILE:")
                            .and_then(|s| s.strip_suffix('>'))
                            .filter(|inner| !inner.is_empty() && !inner.contains(['$', '<', '>']))
                        {
                            explicit_target_refs.push(inner.to_owned());
                        } else if arg.contains("$<") {
                            self.issues.push(Reason::new(
                                "cmake-dynamic",
                                format!(
                                    "{cmake_file}:{} add_test({test_name}) uses generator expression `{}` in COMMAND arguments",
                                    cmd.line,
                                    strip_cmake_anchor(&arg)
                                ),
                            ));
                        } else {
                            plain_args.push(strip_cmake_anchor(&arg));
                        }
                    }
                    self.tests.push(CtestEntry {
                        name: test_name,
                        command_target,
                        explicit_target_refs,
                        plain_args,
                        extra_targets: Vec::new(),
                        cmake_file: cmake_file.to_owned(),
                    });
                }
                _ => {}
            }
        }
        self.dir_includes
            .insert(ctx.cur_dir.clone(), ctx.dir_includes);
        parent_poisoned
    }

    fn search_dirs_for_file(&self, runner: &Runner, file: &str) -> Vec<String> {
        let mut dirs = Vec::<String>::new();
        let mut push_dir = |d: String| {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        };
        if let Some(owners) = self.file_owners.get(file) {
            let mut visited = BTreeSet::<&str>::new();
            let mut queue = VecDeque::<(&str, bool)>::new();
            for owner in owners {
                if visited.insert(owner.as_str()) {
                    queue.push_back((owner.as_str(), true));
                }
            }
            while let Some((tgt, include_private)) = queue.pop_front() {
                if let Some(node) = self.targets.get(tgt) {
                    if include_private {
                        for d in &node.private_includes {
                            push_dir(d.clone());
                        }
                    }
                    for d in &node.public_includes {
                        push_dir(d.clone());
                    }
                    for dep in &node.deps {
                        if visited.insert(dep.as_str()) {
                            queue.push_back((dep.as_str(), false));
                        }
                    }
                }
            }
        }
        // Directory-level `include_directories` from the nearest CMakeLists dir.
        let mut dir = file_dir(file).to_owned();
        loop {
            if let Some(inc) = self.dir_includes.get(&dir) {
                for d in inc {
                    push_dir(d.clone());
                }
                break;
            }
            if dir == runner.root || dir.is_empty() {
                break;
            }
            dir = file_dir(&dir).to_owned();
        }
        // Also collect all public include dirs across project targets so headers
        // that `#include` sibling headers resolve cleanly even when unowned directly.
        if is_c_cpp_header(file) {
            for node in self.targets.values() {
                for d in &node.public_includes {
                    push_dir(d.clone());
                }
                for d in &node.private_includes {
                    push_dir(d.clone());
                }
            }
        }
        push_dir(runner.root.clone());
        dirs
    }

    fn build_include_graph(&mut self, workspace: &Workspace, index: &Index, runner: &Runner) {
        let cc_files: Vec<String> = index
            .files
            .keys()
            .filter(|f| runner.contains(f) && is_c_cpp_file(f))
            .cloned()
            .collect();
        for file in cc_files {
            let Ok(path) = workspace.source_path(&file) else {
                continue;
            };
            let Ok(text) = justless_core::text::read_regular_to_string(&path) else {
                continue;
            };
            let search_dirs = self.search_dirs_for_file(runner, &file);
            let mut in_block_comment = false;
            for (idx, raw) in text.lines().enumerate() {
                let line_no = idx + 1;
                let cleaned = strip_c_like_line_comments_keep_strings(raw, &mut in_block_comment);
                let trimmed = cleaned.trim_start();
                let Some(after_hash) = trimmed.strip_prefix('#') else {
                    continue;
                };
                let after_hash = after_hash.trim_start();
                let Some(after_inc) = after_hash.strip_prefix("include").and_then(|rest| {
                    rest.starts_with(|c: char| c.is_whitespace() || c == '"' || c == '<')
                        .then_some(rest.trim_start())
                }) else {
                    continue;
                };
                let (is_quoted, inc_path) = if let Some(rest) = after_inc.strip_prefix('"') {
                    let Some((p, _)) = rest.split_once('"') else {
                        continue;
                    };
                    (true, p.trim())
                } else if let Some(rest) = after_inc.strip_prefix('<') {
                    let Some((p, _)) = rest.split_once('>') else {
                        continue;
                    };
                    (false, p.trim())
                } else {
                    // `#include SOME_MACRO`
                    self.dynamic_includes.push((file.clone(), line_no));
                    continue;
                };
                if inc_path.is_empty() {
                    continue;
                }
                let mut candidates = Vec::<String>::new();
                if is_quoted {
                    let rel = join_rel(file_dir(&file), inc_path);
                    if let Some(norm) = normalize_rel_path(Path::new(&rel)) {
                        candidates.push(norm);
                    }
                }
                for dir in &search_dirs {
                    let rel = join_rel(dir, inc_path);
                    if let Some(norm) = normalize_rel_path(Path::new(&rel))
                        && !candidates.contains(&norm)
                    {
                        candidates.push(norm);
                    }
                }
                let matched: Vec<String> = candidates
                    .into_iter()
                    .filter(|cand| under(cand, &runner.root) && index.files.contains_key(cand))
                    .collect();
                if matched.is_empty() {
                    self.unresolved_includes
                        .push((file.clone(), line_no, inc_path.to_owned()));
                } else {
                    for target_hdr in matched {
                        self.include_rev
                            .entry(target_hdr)
                            .or_default()
                            .insert(file.clone());
                    }
                }
            }
        }
    }
}

/// Strips `/* ... */` and `// ...` comments while preserving string literals
/// and angle-bracket `#include <...>` paths intact.
fn strip_c_like_line_comments_keep_strings(line: &str, in_block_comment: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if *in_block_comment {
            if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                *in_block_comment = false;
                i += 2;
                out.push(' ');
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                let ch = line[i + 1..].chars().next().unwrap_or(' ');
                out.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            let ch = line[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            *in_block_comment = true;
            i += 2;
            out.push(' ');
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn plan_ctest_runner(
    workspace: &Workspace,
    index: &Index,
    runner: &Runner,
    analysis: &Analysis,
    shared_schemas: &BTreeSet<String>,
    no_fallback: bool,
) -> RunnerPlan {
    let mut reasons: Vec<Reason> = analysis.file_level.values().cloned().collect();
    if let Some(why) = &runner.unreadable {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    if let Some(why) = &runner.discovery.custom {
        reasons.push(Reason::new("test-config", why.clone()));
    }
    let Some(ctest_cfg) = &runner.ctest else {
        reasons.push(Reason::new("runner-facts", "missing CTest configuration"));
        return escalate(runner, full_plan(runner, Vec::new()), reasons, no_fallback);
    };

    let explicit_ignored: HashSet<&str> = analysis
        .ignored
        .iter()
        .filter(|note| note.detail == "no test impact (test.ignore)")
        .map(|note| note.subject.as_str())
        .collect();

    let mut triggered_files = BTreeSet::<&str>::new();
    for (file, _) in &analysis.files {
        if explicit_ignored.contains(file.as_str()) {
            continue;
        }
        if is_schema_migration_file(file) {
            triggered_files.insert(file.as_str());
            reasons.push(Reason::new(
                "schema-migration",
                format!("{file} is a schema migration file; running the full suite"),
            ));
            continue;
        }
        if shared_schemas.contains(file) {
            triggered_files.insert(file.as_str());
            reasons.push(Reason::new(
                "schema-unbounded",
                format!(
                    "{file} is a shared schema file; CTest impact cannot be bounded statically"
                ),
            ));
            continue;
        }
        if !runner.contains(file) && file.contains('/') {
            continue;
        }
        if let Some(reason) = file_trigger(workspace, index, runner, file) {
            triggered_files.insert(file.as_str());
            reasons.push(reason);
        }
    }
    if !analysis.schema_files.is_empty() {
        let mut schema_texts = Texts::new(workspace);
        for file in &analysis.schema_files {
            if triggered_files.contains(file.as_str()) || explicit_ignored.contains(file.as_str()) {
                continue;
            }
            if let Some((reader, line)) =
                schema_runtime_read(index, &mut schema_texts, runner, file)
            {
                triggered_files.insert(file.as_str());
                reasons.push(Reason::new(
                    "schema-runtime-load",
                    format!(
                        "{file} is read dynamically at runtime at {reader}:{line}; running the full suite"
                    ),
                ));
            }
        }
    }

    let graph = CMakeWorkspaceGraph::build(workspace, index, runner);
    reasons.extend(graph.issues.iter().cloned());

    // Collect code-index file dependents for changed C/C++ files.
    let definitions = &index.definitions;
    let mut index_file_reach = BTreeMap::<String, BTreeSet<String>>::new();
    for seed in &analysis.seeds {
        let seed_file = &definitions[seed.id].location.file;
        if !runner.contains(seed_file) || !is_c_cpp_file(seed_file) {
            continue;
        }
        let bucket = index_file_reach.entry(seed_file.clone()).or_default();
        for &dep_id in seed.dependents.keys().chain(seed.tests.keys()) {
            let dep_file = &definitions[dep_id].location.file;
            if runner.contains(dep_file) && is_c_cpp_file(dep_file) {
                bucket.insert(dep_file.clone());
            }
        }
        for dep_file in seed.files.keys() {
            if runner.contains(dep_file) && is_c_cpp_file(dep_file) {
                bucket.insert(dep_file.clone());
            }
        }
    }

    // Map each changed file under `runner.root` to directly affected CMake targets.
    let mut direct_targets = BTreeMap::<String, String>::new();
    for (file, _) in &analysis.files {
        if !runner.contains(file) {
            continue;
        }
        if explicit_ignored.contains(file.as_str()) || triggered_files.contains(file.as_str()) {
            continue;
        }
        if analysis.deleted.contains(file) {
            if !graph.file_owners.contains_key(file) && inert(file) {
                continue;
            }
            reasons.push(Reason::new(
                "deleted-module",
                format!("{file} was deleted; CMake target impact cannot be verified statically"),
            ));
            continue;
        }
        if is_c_cpp_header(file) {
            if let Some((site, line)) = graph.dynamic_includes.first() {
                reasons.push(Reason::new(
                    "cmake-dynamic",
                    format!(
                        "{site}:{line} uses a macro #include, so header impact for {file} cannot be verified statically"
                    ),
                ));
            }
            let base = file_name(file);
            if let Some((site, line, inc)) = graph
                .unresolved_includes
                .iter()
                .find(|(_, _, inc)| file_name(inc) == base)
            {
                reasons.push(Reason::new(
                    "cmake-dynamic",
                    format!(
                        "{site}:{line} has unresolved #include \"{inc}\" matching changed header {file}"
                    ),
                ));
            }
        }

        // BFS over `#include` reverse edges + code-index reachability.
        let mut reached_files = BTreeSet::<String>::new();
        let mut queue = VecDeque::<String>::new();
        reached_files.insert(file.clone());
        queue.push_back(file.clone());
        while let Some(cur) = queue.pop_front() {
            if let Some(includers) = graph.include_rev.get(&cur) {
                for inc in includers {
                    if reached_files.insert(inc.clone()) {
                        queue.push_back(inc.clone());
                    }
                }
            }
            if let Some(code_deps) = index_file_reach.get(&cur) {
                for dep in code_deps {
                    if reached_files.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }

        let mut mapped_any = false;
        for rf in &reached_files {
            if let Some(owners) = graph.file_owners.get(rf) {
                for tgt in owners {
                    mapped_any = true;
                    direct_targets.entry(tgt.clone()).or_insert_with(|| {
                        if rf == file {
                            format!("changed {file}")
                        } else {
                            format!("{rf} includes/uses changed {file}")
                        }
                    });
                }
            }
        }
        if !mapped_any && !inert(file) {
            reasons.push(Reason::new(
                "cmake-unowned",
                format!("{file} does not map to any static CMake target"),
            ));
        }
    }

    // Reverse BFS over CMake `target_link_libraries` / `add_dependencies`.
    let mut rev_deps = HashMap::<&str, Vec<&str>>::new();
    for node in graph.targets.values() {
        for dep in &node.deps {
            rev_deps
                .entry(dep.as_str())
                .or_default()
                .push(node.name.as_str());
        }
    }
    for list in rev_deps.values_mut() {
        list.sort_unstable();
        list.dedup();
    }

    let mut reached_targets = BTreeMap::<String, (String, Vec<String>)>::new();
    let mut queue = VecDeque::<String>::new();
    for (tgt, origin) in &direct_targets {
        if graph.targets.contains_key(tgt) {
            reached_targets.insert(tgt.clone(), (origin.clone(), vec![tgt.clone()]));
            queue.push_back(tgt.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        let (origin, chain) = reached_targets[&cur].clone();
        if let Some(parents) = rev_deps.get(cur.as_str()) {
            for &parent in parents {
                if !reached_targets.contains_key(parent) {
                    let mut next_chain = Vec::with_capacity(chain.len() + 1);
                    next_chain.push(parent.to_owned());
                    next_chain.extend(chain.iter().cloned());
                    reached_targets.insert(parent.to_owned(), (origin.clone(), next_chain));
                    queue.push_back(parent.to_owned());
                }
            }
        }
    }

    // Collect affected CTest entries.
    let mut selected_map = BTreeMap::<String, Selected>::new();
    let mut selected_cmd_targets = BTreeSet::<String>::new();
    for entry in &graph.tests {
        let mut matched_target = None;
        for tgt in std::iter::once(&entry.command_target).chain(entry.extra_targets.iter()) {
            if let Some((origin, chain)) = reached_targets.get(tgt) {
                matched_target = Some((tgt.as_str(), origin, chain));
                break;
            }
        }
        if let Some((tgt, origin, chain)) = matched_target {
            selected_cmd_targets.insert(entry.command_target.clone());
            for extra in &entry.extra_targets {
                selected_cmd_targets.insert(extra.clone());
            }
            let why = if chain.len() == 1 {
                format!("target {tgt} ({origin})")
            } else {
                format!("{} ({origin})", chain.join(" -> "))
            };
            selected_map.entry(entry.name.clone()).or_insert(Selected {
                id: entry.name.clone(),
                target: entry.command_target.clone(),
                confidence: "exact",
                why,
            });
        }
    }

    // Ensure every affected CMake target is covered transitively by at least one selected test.
    if !reached_targets.is_empty() {
        let mut covered = BTreeSet::<&str>::new();
        let mut fwd = VecDeque::<&str>::new();
        for tgt in &selected_cmd_targets {
            if covered.insert(tgt.as_str()) {
                fwd.push_back(tgt.as_str());
            }
        }
        while let Some(cur) = fwd.pop_front() {
            if let Some(node) = graph.targets.get(cur) {
                for dep in &node.deps {
                    if covered.insert(dep.as_str()) {
                        fwd.push_back(dep.as_str());
                    }
                }
            }
        }
        for tgt in reached_targets.keys() {
            if !covered.contains(tgt.as_str()) {
                reasons.push(Reason::new(
                    "no-tests",
                    format!("CMake target `{tgt}` changed, but no static CTest test depends on it"),
                ));
            }
        }
    }

    let indexed = graph.tests.len();
    let selected_names: Vec<String> = selected_map.keys().cloned().collect();
    let mut plan = full_plan(runner, Vec::new());
    plan.indexed = indexed;
    plan.steps.clear();
    if selected_names.is_empty() {
        plan.mode = Mode::Nothing;
    } else {
        let pattern = format!(
            "^({})$",
            selected_names
                .iter()
                .map(|n| regex_escaped(n))
                .collect::<Vec<_>>()
                .join("|")
        );
        let mut argv = ctest_cfg.prefix.clone();
        argv.push("-R".into());
        argv.push(pattern);
        if selected_names.len() > MAX_NAMES || argv_bytes(&argv) > MAX_ARGV_BYTES {
            reasons.push(Reason::new(
                "long-filter",
                format!(
                    "{} selected CTest tests make a -R filter too long to pass",
                    selected_names.len()
                ),
            ));
        }
        let mut step = Step::new(StepKind::Filtered, argv);
        step.names.insert("*".into(), selected_names.clone());
        plan.mode = Mode::Subset;
        plan.selected = selected_names.len();
        plan.tests = selected_map.into_values().collect();
        plan.steps.push(step);
    }

    if plan.indexed > 0 && plan.mode == Mode::Subset {
        let share = plan.selected * 100 / plan.indexed;
        if share >= TOO_BROAD_PERCENT {
            reasons.push(Reason::new(
                "too-broad",
                format!(
                    "the subset reaches {share}% of indexed {}",
                    plural_noun(runner.kind.unit())
                ),
            ));
        }
    }
    reasons.sort_by(|a, b| (a.code, &a.message).cmp(&(b.code, &b.message)));
    reasons.dedup_by(|a, b| a.code == b.code && a.message == b.message);
    escalate(runner, plan, reasons, no_fallback)
}

/// Every runner's full suite, for plain `justless test`.
pub fn full_suite(runners: &[Runner]) -> Plan {
    Plan {
        version: 1,
        base: "full suite".into(),
        note: None,
        changes: Vec::new(),
        seeds: Vec::new(),
        ignored: Vec::new(),
        runners: runners
            .iter()
            .map(|runner| {
                let mut plan = full_plan(runner, Vec::new());
                if let Some(flag) = &runner.selects {
                    plan.mode = Mode::Command;
                    plan.reasons.push(Reason::new(
                        "command-selects",
                        format!("the command already selects tests ({flag})"),
                    ));
                }
                if let Some(why) = &runner.unreadable {
                    plan.reasons.push(Reason::new("test-config", why.clone()));
                }
                plan
            })
            .collect(),
    }
}

/// The full suite of each runner, with `why` the code index could not open: no
/// subset can be chosen, so the command runs as given. A `--base` is still checked,
/// so a mistyped one is reported as it is with an index.
pub fn without_index(
    workspace: &Workspace,
    runners: &[Runner],
    why: &str,
    base: Option<&str>,
) -> Result<Plan> {
    if base.is_some() {
        let inside = git_text(workspace, &["rev-parse", "--is-inside-work-tree"]);
        anyhow::ensure!(
            inside.as_deref() == Some("true"),
            "--base needs a Git repository"
        );
        Since::resolve(workspace, false, base)?;
    }
    let mut plan = full_suite(runners);
    plan.base = NO_INDEX.into();
    for runner in &mut plan.runners {
        runner.reasons.push(Reason::new("index", why));
    }
    Ok(plan)
}

/// The base of a plan made without the code index.
pub const NO_INDEX: &str = "no code index";

/// A runner's directory on disk.
pub fn runner_dir(workspace: &Workspace, relative: &str) -> std::path::PathBuf {
    if relative.is_empty() {
        workspace.root.clone()
    } else {
        workspace.root.join(Path::new(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_argv_keeps_user_test_arguments_after_its_own_flags() {
        let base: Vec<String> = ["cargo", "test", "--offline", "--", "--nocapture"]
            .map(String::from)
            .to_vec();
        let argv = cargo_argv(
            &base,
            &["-p".into(), "api".into(), "--lib".into()],
            &["tests::a".into(), "--exact".into()],
        );
        assert_eq!(
            argv.join(" "),
            "cargo test --offline -p api --lib -- --nocapture tests::a --exact"
        );
    }

    #[test]
    fn macro_spans_cover_their_bodies() {
        let lines: Vec<String> = [
            "fn a() {}",
            "macro_rules! check {",
            "    ($x:expr) => {",
            "        assert!($x)",
            "    };",
            "}",
            "fn b() {}",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(macro_spans(&lines), vec![("check".to_owned(), 2, 6)]);
    }

    #[test]
    fn black_box_targets_name_their_binaries() {
        let bins = black_box_bins("Command::new(env!(\"CARGO_BIN_EXE_api\")); cargo_bin(\"tool\")");
        assert_eq!(bins, BTreeSet::from(["api".to_owned(), "tool".to_owned()]));
    }

    #[test]
    fn inert_files_are_documentation_and_metadata() {
        assert!(inert("docs/pricing.md"));
        assert!(inert("README.md"));
        assert!(inert(".github/workflows/ci.yml"));
        assert!(!inert("fixtures/orders.json"));
        assert!(!inert("src/notes.txt"));
    }

    #[test]
    fn tokens_skip_comments_and_keywords() {
        let found = tokens(&[
            "use crate::tax::vat;",
            "// a comment",
            "#[allow(dead_code)]",
        ]);
        assert_eq!(found, BTreeSet::from(["tax".to_owned(), "vat".to_owned()]));
    }

    #[test]
    fn code_uses_functions_by_calling_them() {
        assert!(used_as(
            "        write!(f, \"{}\", grouped(self.0))",
            "grouped",
            "function"
        ));
        assert!(used_as(
            "    let x = parse::<u8>(text);",
            "parse",
            "function"
        ));
        assert!(!used_as("    let grouped = 3;", "grouped", "function"));
        assert!(!used_as("fn main() {", "main", "function"));
        assert!(!used_as("    regrouped(1)", "grouped", "function"));
        assert!(used_as("    let rate: Rate = x;", "Rate", "struct"));
        assert!(comment_only("    // grouped(1)"));
        assert!(!comment_only("    /// grouped(1)"));
        assert!(!comment_only("#[test]"));
        assert!(doc_line("//! assert_eq!(peak(&[1]), 1);"));
    }

    #[test]
    fn relative_paths_resolve_against_the_file_that_names_them() {
        assert_eq!(
            literals("#![doc = include_str!(\"../README.md\")]"),
            ["../README.md"]
        );
        assert_eq!(literals("open('data/rates.json')"), ["data/rates.json"]);
        assert_eq!(
            resolve("reports/src/lib.rs", "../README.md").as_deref(),
            Some("reports/README.md")
        );
        assert_eq!(
            resolve("src/lib.rs", "./data/x.json").as_deref(),
            Some("src/data/x.json")
        );
        assert_eq!(resolve("lib.rs", "../../x"), None);
        assert_eq!(resolve("src/lib.rs", "/etc/passwd"), None);
    }

    #[test]
    fn doc_examples_are_the_code_blocks() {
        let rust = Docs::read(
            "//! Helpers.\n//!\n//! ```\n//! assert_eq!(peak(&[1]), 1);\n//! ```\n/// Uses peak.\nfn a() {}\n",
        );
        assert!(rust.at(4).is_some_and(|docs| docs.in_example(4, false)));
        assert!(rust.at(6).is_some_and(|docs| !docs.in_example(6, false)));
        let markdown = markdown_examples(
            "# x\n\n```\nassert_eq!(mean(&[2]), 2);\n```\nmean is the average.\n",
        );
        assert!(markdown.iter().any(|e| e.start <= 4 && 4 <= e.end));
        assert!(!markdown.iter().any(|e| e.start <= 6 && 6 <= e.end));
        // Methods match whatever generics rustdoc prints with their type.
        let method = |kind: &str| Definition {
            qualified: "probe::Shop::total".into(),
            kind: kind.into(),
            location: Location {
                file: "src/lib.rs".into(),
                start: 1,
                end: 3,
            },
            declaration: 2,
            test: false,
        };
        assert_eq!(doc_filter(&method("method")), "::total (line ");
        assert_eq!(doc_filter(&method("function")), "Shop::total");
    }

    #[test]
    fn go_subsets_name_the_tests_they_ran() {
        let base: Vec<String> = ["go", "test", "-count=1", "./..."]
            .map(String::from)
            .to_vec();
        assert_eq!(
            go_argv(&base, &["./cart".into()]).join(" "),
            "go test -v -count=1 ./cart"
        );
        let json: Vec<String> = ["go", "test", "-json"].map(String::from).to_vec();
        assert_eq!(
            go_argv(&json, &["./cart".into()]).join(" "),
            "go test -json ./cart"
        );
    }

    #[test]
    fn python_modules_have_dotted_paths() {
        assert_eq!(dotted("billing/rates.py").as_deref(), Some("billing.rates"));
        assert_eq!(
            dotted("src/billing/__init__.py").as_deref(),
            Some("billing")
        );
    }

    #[test]
    fn a_rename_is_an_alias() {
        assert_eq!(aliases("pub use inner::price as cost;", "price"), ["cost"]);
        assert_eq!(
            aliases("    price as cost, other as r#type,", "other"),
            ["type"]
        );
        assert_eq!(aliases("extern crate price as cost;", "price"), ["cost"]);
        for (line, word) in [
            ("let x = price as u8;", "price"),
            ("<Shop as Display>::fmt(&shop, f)", "Shop"),
            ("use inner::prices as cost;", "price"),
            ("use inner::price as _;", "price"),
            ("use inner::price;", "price"),
        ] {
            assert!(aliases(line, word).is_empty(), "{line}");
        }
    }

    fn git_repo(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::TempDir::new().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "init"]);
        let workspace = Workspace::discover(Some(dir.path())).unwrap();
        (dir, workspace)
    }

    fn plan_for(workspace: &Workspace, command: Option<&[&str]>, no_fallback: bool) -> Plan {
        let index = Index::open(workspace).unwrap();
        let owned: Option<Vec<String>> =
            command.map(|words| words.iter().map(|w| (*w).to_owned()).collect());
        let runners = crate::runners::detect(workspace, &index, owned.as_deref()).unwrap();
        plan(
            workspace,
            &index,
            runners,
            &TestSettings::default(),
            no_fallback,
            None,
        )
        .unwrap()
    }

    #[test]
    fn cargo_nextest_selects_subset_skips_doctests_and_widens_on_nextest_config() {
        let (dir, workspace) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "/// Adds tax.\n",
                    "///\n",
                    "/// ```\n",
                    "/// assert_eq!(demo_pkg::vat(100), 20);\n",
                    "/// ```\n",
                    "pub fn vat(cents: u64) -> u64 { cents / 5 }\n",
                    "pub fn fee(cents: u64) -> u64 { cents + 1 }\n",
                    "#[cfg(test)]\nmod tests {\n",
                    "    #[test] fn vat_works() { assert_eq!(super::vat(100), 20); }\n",
                    "    #[test] fn fee_works() { assert_eq!(super::fee(10), 11); }\n",
                    "    #[test] fn extra_one() { assert_eq!(1, 1); }\n",
                    "    #[test] fn extra_two() { assert_eq!(2, 2); }\n",
                    "}\n",
                ),
            ),
            (".config/nextest.toml", "[profile.default]\nretries = 0\n"),
        ]);

        // Edit vat(): nextest selects ONLY vat_works with nextest binary ID `demo-pkg`,
        // and NEVER emits a `--doc` step (since nextest does not run doctests).
        let lib = dir.path().join("src/lib.rs");
        let text = fs::read_to_string(&lib).unwrap();
        fs::write(&lib, text.replace("cents / 5", "cents * 20 / 100")).unwrap();

        let p = plan_for(
            &workspace,
            Some(&["cargo", "nextest", "run", "--offline"]),
            false,
        );
        let r = &p.runners[0];
        assert_eq!(r.runner, Kind::Nextest);
        assert_eq!(r.mode, Mode::Subset);
        assert_eq!(r.steps.len(), 1);
        assert_eq!(r.steps[0].kind, StepKind::Filtered);
        assert!(
            !r.steps.iter().any(|s| s.kind == StepKind::Doctests),
            "nextest must never select doctests"
        );
        assert_eq!(
            r.steps[0].argv.join(" "),
            "cargo nextest run --offline -p demo-pkg --lib -- tests::vat_works --exact"
        );
        assert_eq!(
            r.steps[0].names.get("demo-pkg").map(Vec::as_slice),
            Some(&["tests::vat_works".to_owned()][..])
        );

        // Editing `.config/nextest.toml` forces full suite for Nextest.
        fs::write(&lib, text).unwrap();
        fs::write(
            dir.path().join(".config/nextest.toml"),
            "[profile.default]\nretries = 1\n",
        )
        .unwrap();
        let cfg = plan_for(
            &workspace,
            Some(&["cargo", "nextest", "run", "--offline"]),
            false,
        );
        assert_eq!(cfg.runners[0].mode, Mode::Full);
        assert_eq!(cfg.runners[0].reasons[0].code, "test-config");
    }

    #[test]
    fn bun_node_playwright_subsets_and_js_conservative_fallbacks_hold() {
        let (dir, workspace) = git_repo(&[
            ("package.json", r#"{"scripts":{"test":"bun test"}}"#),
            ("bunfig.toml", "[test]\npreload = [\"./src/preload.ts\"]\n"),
            ("src/preload.ts", "export const loaded = true;\n"),
            (
                "src/tax.ts",
                "export function vat(n: number) { return n / 5; }\n",
            ),
            (
                "src/index.ts",
                "export { vat as computeVat } from './tax';\n",
            ),
            ("src/other.ts", "export function noop() { return 1; }\n"),
            ("src/a.ts", "export function alpha() { return 1; }\n"),
            (
                "src/tax.test.ts",
                "import { computeVat } from './index';\ntest('vat', () => { computeVat(10); });\n",
            ),
            (
                "src/other.test.ts",
                "import { noop } from './other';\ntest('noop', () => { noop(); });\n",
            ),
            (
                "src/a.test.ts",
                "import { alpha } from './a';\ntest('a', () => { alpha(); });\n",
            ),
            (
                "test/a.test.js",
                "import { alpha } from '../src/a.ts';\ntest('a', () => alpha());\n",
            ),
            ("test/b.test.js", "test('b', () => {});\n"),
            ("test/c.test.js", "test('c', () => {});\n"),
            (
                "src/e2e.spec.ts",
                "import { alpha } from './a';\ntest('e2e', () => alpha());\n",
            ),
            ("src/e2e2.spec.ts", "test('e2e2', () => {});\n"),
            ("src/e2e3.spec.ts", "test('e2e3', () => {});\n"),
        ]);

        // 1. Barrel re-export: editing `src/tax.ts` selects `src/tax.test.ts` via `src/index.ts` under Bun!
        let tax = dir.path().join("src/tax.ts");
        let orig_tax = fs::read_to_string(&tax).unwrap();
        fs::write(&tax, orig_tax.replace("n / 5", "n * 0.2")).unwrap();
        let p = plan_for(&workspace, Some(&["bun", "test"]), false);
        assert_eq!(p.runners[0].runner, Kind::Bun);
        assert_eq!(p.runners[0].mode, Mode::Subset);
        assert_eq!(
            p.runners[0].steps[0].argv,
            ["bun", "test", "src/tax.test.ts"]
        );
        fs::write(&tax, orig_tax).unwrap();

        // 2. Node --test and Playwright positive subsets!
        let a_file = dir.path().join("src/a.ts");
        let orig_a = fs::read_to_string(&a_file).unwrap();
        fs::write(&a_file, orig_a.replace("return 1", "return 2")).unwrap();

        let node_p = plan_for(&workspace, Some(&["node", "--test"]), false);
        assert_eq!(node_p.runners[0].runner, Kind::NodeTest);
        assert_eq!(node_p.runners[0].mode, Mode::Subset);
        assert!(
            node_p.runners[0].steps[0]
                .argv
                .contains(&"test/a.test.js".to_owned()),
            "{:?}",
            node_p.runners[0].steps[0].argv
        );
        assert!(
            !node_p.runners[0].steps[0]
                .argv
                .contains(&"src/e2e.spec.ts".to_owned()),
            "node --test must not collect .spec.ts files"
        );

        let pw_p = plan_for(&workspace, Some(&["playwright", "test"]), false);
        assert_eq!(pw_p.runners[0].runner, Kind::Playwright);
        assert_eq!(pw_p.runners[0].mode, Mode::Subset);
        assert!(
            pw_p.runners[0].steps[0]
                .argv
                .contains(&"src/e2e.spec.ts".to_owned()),
            "{:?}",
            pw_p.runners[0].steps[0].argv
        );
        fs::write(&a_file, orig_a).unwrap();

        // 3. Config-referenced preload file triggers `test-config` full-suite fallback!
        let preload = dir.path().join("src/preload.ts");
        let orig_preload = fs::read_to_string(&preload).unwrap();
        fs::write(&preload, "export const loaded = false;\n").unwrap();
        let preload_p = plan_for(&workspace, Some(&["bun", "test"]), false);
        assert_eq!(preload_p.runners[0].mode, Mode::Full);
        assert_eq!(preload_p.runners[0].reasons[0].code, "test-config");
        fs::write(&preload, orig_preload).unwrap();

        // 4. Computed dynamic import triggers `dynamic-import` full-suite fallback!
        fs::write(
            dir.path().join("src/loader.ts"),
            "export const load = (x: string) => import(`./${x}`);\n",
        )
        .unwrap();
        fs::write(&a_file, "export function alpha() { return 3; }\n").unwrap();
        let dyn_p = plan_for(&workspace, Some(&["bun", "test"]), false);
        assert_eq!(dyn_p.runners[0].mode, Mode::Full);
        assert!(
            dyn_p.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "dynamic-import"),
            "{:?}",
            dyn_p.runners[0]
                .reasons
                .iter()
                .map(|r| (r.code, &r.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rspec_selects_subset_and_falls_back_conservatively_on_helpers_and_dynamic_loaders() {
        let (dir, workspace) = git_repo(&[
            ("Gemfile", "gem 'rspec'\n"),
            (".rspec", "--format documentation\n"),
            ("spec/spec_helper.rb", "RSpec.configure { |_c| }\n"),
            (
                "lib/order.rb",
                "class Order\n  def total(x)\n    x + 1\n  end\nend\n",
            ),
            (
                "lib/other.rb",
                "class Other\n  def run\n    1\n  end\nend\n",
            ),
            (
                "spec/order_spec.rb",
                "require_relative '../lib/order'\nRSpec.describe Order do\n  it 'adds' do\n    expect(Order.new.total(1)).to eq(2)\n  end\nend\n",
            ),
            (
                "spec/other_spec.rb",
                "require_relative '../lib/other'\nRSpec.describe Other do\n  it 'runs' do\n    expect(Other.new.run).to eq(1)\n  end\nend\n",
            ),
            (
                "spec/third_spec.rb",
                "RSpec.describe 'Third' do\n  it 'ok' do\n    expect(1).to eq(1)\n  end\nend\n",
            ),
        ]);

        // Positive subset via require_relative + auto-detected `bundle exec rspec`.
        let order = dir.path().join("lib/order.rb");
        let orig = fs::read_to_string(&order).unwrap();
        fs::write(&order, orig.replace("x + 1", "x + 2")).unwrap();
        let p = plan_for(&workspace, None, false);
        assert_eq!(p.runners[0].runner, Kind::Rspec);
        assert_eq!(p.runners[0].mode, Mode::Subset);
        assert_eq!(
            p.runners[0].steps[0].argv,
            ["bundle", "exec", "rspec", "spec/order_spec.rb"]
        );

        // Editing spec_helper.rb triggers `test-config` full-suite fallback.
        fs::write(&order, &orig).unwrap();
        let helper = dir.path().join("spec/spec_helper.rb");
        let orig_helper = fs::read_to_string(&helper).unwrap();
        fs::write(&helper, "RSpec.configure { |c| c.order = :random }\n").unwrap();
        let helper_p = plan_for(&workspace, None, false);
        assert_eq!(helper_p.runners[0].mode, Mode::Full);
        assert_eq!(helper_p.runners[0].reasons[0].code, "test-config");

        // Dynamic `Dir.glob` require forces full-suite fallback on non-spec `.rb` edits.
        fs::write(
            &helper,
            "Dir.glob('spec/support/**/*.rb').each { |f| require f }\n",
        )
        .unwrap();
        // Commit helper so only `lib/order.rb` is dirty.
        assert!(
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qam",
                    "loader"
                ])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(&order, orig.replace("x + 1", "x + 3")).unwrap();
        let dyn_p = plan_for(&workspace, None, false);
        assert_eq!(dyn_p.runners[0].mode, Mode::Full);
        assert!(
            dyn_p.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "dynamic-import"),
            "{:?}",
            dyn_p.runners[0]
                .reasons
                .iter()
                .map(|r| r.code)
                .collect::<Vec<_>>()
        );
        let _ = orig_helper;
    }

    #[test]
    fn dart_and_flutter_select_convention_and_graph_affected_tests() {
        // 1. Pure Dart package with barrel re-export (`lib/demo.dart`), `package:` import,
        //    and convention `lib/tax.dart` -> `test/tax_test.dart`.
        let (dir, workspace) = git_repo(&[
            ("pubspec.yaml", "name: demo_dart\nversion: 1.0.0\n"),
            ("lib/demo.dart", "export 'src/calc.dart';\n"),
            (
                "lib/src/calc.dart",
                "int vat(int cents) {\n  return cents ~/ 5;\n}\n",
            ),
            ("lib/other.dart", "int noop() {\n  return 1;\n}\n"),
            (
                "test/calc_test.dart",
                "import 'package:demo_dart/demo.dart';\nvoid main() {\n  test('vat', () {\n    vat(100);\n  });\n}\n",
            ),
            (
                "test/summary_test.dart",
                "import 'package:demo_dart/src/calc.dart';\nvoid main() {\n  test('summary', () {\n    vat(200);\n  });\n}\n",
            ),
            (
                "test/other_test.dart",
                "import 'package:demo_dart/other.dart';\nvoid main() {\n  test('other', () {\n    noop();\n  });\n}\n",
            ),
            (
                "test/third_test.dart",
                "void main() {\n  test('third', () {});\n}\n",
            ),
            (
                "test/fourth_test.dart",
                "void main() {\n  test('fourth', () {});\n}\n",
            ),
        ]);

        let calc = dir.path().join("lib/src/calc.dart");
        let orig = fs::read_to_string(&calc).unwrap();
        fs::write(&calc, orig.replace("cents ~/ 5", "cents * 20 ~/ 100")).unwrap();

        let dart_plan = plan_for(&workspace, None, false);
        let r = &dart_plan.runners[0];
        assert_eq!(r.runner, Kind::DartTest);
        assert_eq!(r.mode, Mode::Subset);
        assert_eq!(
            r.steps[0].argv,
            [
                "dart",
                "test",
                "test/calc_test.dart",
                "test/summary_test.dart"
            ]
        );

        // 2. Flutter package (`sdk: flutter`) auto-detects `flutter test` and selects
        //    the affected widget test file.
        let (fdir, fws) = git_repo(&[
            (
                "pubspec.yaml",
                "name: demo_flutter\ndependencies:\n  flutter:\n    sdk: flutter\n",
            ),
            (
                "lib/counter.dart",
                "int increment(int n) {\n  return n + 1;\n}\n",
            ),
            (
                "test/counter_test.dart",
                "import 'package:demo_flutter/counter.dart';\nvoid main() {\n  testWidgets('increments', () {\n    increment(1);\n  });\n}\n",
            ),
            (
                "test/a_test.dart",
                "void main() {\n  test('a', () {});\n}\n",
            ),
            (
                "test/b_test.dart",
                "void main() {\n  test('b', () {});\n}\n",
            ),
        ]);
        let counter = fdir.path().join("lib/counter.dart");
        let orig_counter = fs::read_to_string(&counter).unwrap();
        fs::write(&counter, orig_counter.replace("n + 1", "n + 2")).unwrap();

        let flutter_plan = plan_for(&fws, None, false);
        let fr = &flutter_plan.runners[0];
        assert_eq!(fr.runner, Kind::DartTest);
        assert_eq!(fr.mode, Mode::Subset);
        assert_eq!(
            fr.steps[0].argv,
            ["flutter", "test", "test/counter_test.dart"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_runner_config_that_cannot_be_read_runs_the_whole_suite_without_blocking() {
        // Files, the configuration made a named pipe, the changed file, a label.
        type Project<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str, &'a str);
        let projects: [Project; 5] = [
            (
                &[
                    ("pyproject.toml", "[project]\nname = \"calc\"\n"),
                    ("calc/__init__.py", ""),
                    ("calc/ops.py", "def add(a, b):\n    return a + b\n"),
                    (
                        "tests/test_ops.py",
                        "from calc.ops import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
                    ),
                    (
                        "tests/test_other.py",
                        "def test_other():\n    assert True\n",
                    ),
                ],
                "pytest.ini",
                "calc/ops.py",
                "pytest",
            ),
            (
                &[
                    ("deno.json", "{ \"tasks\": {} }\n"),
                    (
                        "src/calc.ts",
                        "export function add(a: number, b: number) {\n  return a + b;\n}\n",
                    ),
                    (
                        "src/calc_test.ts",
                        "import { add } from './calc.ts';\nDeno.test('add', () => {\n  add(1, 2);\n});\n",
                    ),
                    ("src/other_test.ts", "Deno.test('other', () => {});\n"),
                ],
                "deno.jsonc",
                "src/calc.ts",
                "deno",
            ),
            (
                &[
                    (
                        "pubspec.yaml",
                        "name: demo\ndev_dependencies:\n  test: any\n",
                    ),
                    (
                        "lib/calc.dart",
                        "int add(int a, int b) {\n  return a + b;\n}\n",
                    ),
                    (
                        "test/calc_test.dart",
                        "import 'package:demo/calc.dart';\nvoid main() {\n  test('add', () {\n    add(1, 2);\n  });\n}\n",
                    ),
                    (
                        "test/other_test.dart",
                        "void main() {\n  test('other', () {});\n}\n",
                    ),
                ],
                "dart_test.yaml",
                "lib/calc.dart",
                "dart",
            ),
            (
                &[
                    (
                        "pom.xml",
                        "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>com.acme</groupId>\n  <artifactId>calc</artifactId>\n  <version>1</version>\n</project>\n",
                    ),
                    (
                        "src/main/java/com/acme/Calc.java",
                        "package com.acme;\n\npublic class Calc {\n    public int add(int a, int b) {\n        return a + b;\n    }\n}\n",
                    ),
                    (
                        "src/test/java/com/acme/CalcTest.java",
                        "package com.acme;\n\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        new Calc().add(1, 2);\n    }\n}\n",
                    ),
                    (
                        "src/test/java/com/acme/OtherTest.java",
                        "package com.acme;\n\nimport org.junit.jupiter.api.Test;\n\nclass OtherTest {\n    @Test\n    void works() {}\n}\n",
                    ),
                ],
                ".mvn/maven.config",
                "src/main/java/com/acme/Calc.java",
                "maven",
            ),
            (
                &[
                    ("build.gradle", "plugins {\n    id 'java'\n}\n"),
                    (
                        "src/main/java/com/acme/Calc.java",
                        "package com.acme;\n\npublic class Calc {\n    public int add(int a, int b) {\n        return a + b;\n    }\n}\n",
                    ),
                    (
                        "src/test/java/com/acme/CalcTest.java",
                        "package com.acme;\n\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        new Calc().add(1, 2);\n    }\n}\n",
                    ),
                    (
                        "src/test/java/com/acme/OtherTest.java",
                        "package com.acme;\n\nimport org.junit.jupiter.api.Test;\n\nclass OtherTest {\n    @Test\n    void works() {}\n}\n",
                    ),
                ],
                "settings.gradle",
                "src/main/java/com/acme/Calc.java",
                "gradle",
            ),
        ];
        for (files, config, changed, label) in projects {
            let (dir, workspace) = git_repo(files);
            let source = dir.path().join(changed);
            let text = fs::read_to_string(&source).unwrap();
            fs::write(&source, text.replace("a + b", "b + a")).unwrap();
            let pipe = dir.path().join(config);
            fs::create_dir_all(pipe.parent().unwrap()).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap();
            assert!(made.success());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let plan = plan_for(&workspace, None, false);
                let runner = &plan.runners[0];
                let reasons = runner
                    .reasons
                    .iter()
                    .map(|reason| reason.message.clone())
                    .collect::<Vec<_>>();
                let _ = tx.send((runner.mode, reasons));
                drop(dir);
            });
            let (mode, reasons) = match rx.recv_timeout(std::time::Duration::from_secs(20)) {
                Ok(result) => result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("{label}: selection blocked on a named pipe")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("{label}: selection panicked")
                }
            };
            assert_eq!(mode, Mode::Full, "{label}: {reasons:?}");
            let why = format!(
                "{config} could not be read (not a regular file), so its test rules are unknown"
            );
            assert!(reasons.contains(&why), "{label}: {reasons:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_pytest_config_falls_back_like_any_custom_configuration() {
        let files: &[(&str, &str)] = &[
            ("calc/__init__.py", ""),
            ("calc/ops.py", "def add(a, b):\n    return a + b\n"),
            (
                "tests/test_ops.py",
                "from calc.ops import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n",
            ),
            (
                "tests/test_other.py",
                "def test_other():\n    assert True\n",
            ),
        ];
        let (dir, workspace) = git_repo(files);
        // pytest reads tox.ini when neither pytest.ini nor pyproject.toml exists.
        let made = std::process::Command::new("mkfifo")
            .arg(dir.path().join("tox.ini"))
            .status()
            .unwrap();
        assert!(made.success());
        let why = "tox.ini could not be read (not a regular file), so its test rules are unknown";
        let summary = |command: Option<&[&str]>, no_fallback: bool| {
            let plan = plan_for(&workspace, command, no_fallback);
            let runner = &plan.runners[0];
            let reasons = runner
                .reasons
                .iter()
                .map(|reason| reason.message.clone())
                .collect::<Vec<_>>();
            (runner.mode, reasons)
        };
        // Nothing changed, so nothing runs, as with any other configuration.
        assert_eq!(summary(Some(&["pytest"]), false).0, Mode::Nothing);
        let source = dir.path().join("calc/ops.py");
        let text = fs::read_to_string(&source).unwrap();
        fs::write(&source, text.replace("a + b", "b + a")).unwrap();
        let (mode, reasons) = summary(Some(&["pytest"]), false);
        assert_eq!(mode, Mode::Full, "{reasons:?}");
        assert!(reasons.iter().any(|reason| reason == why), "{reasons:?}");
        // A command that already selects tests still runs as given.
        let (mode, reasons) = summary(Some(&["pytest", "-k", "add"]), false);
        assert_eq!(mode, Mode::Command, "{reasons:?}");
        // --no-fallback keeps the subset, labeled as low confidence.
        assert_eq!(summary(Some(&["pytest"]), true).0, Mode::LowConfidence);
    }

    #[test]
    fn deno_selects_convention_and_graph_affected_tests_and_preserves_script_args() {
        let (dir, workspace) = git_repo(&[
            (
                "deno.json",
                "{\n  \"tasks\": { \"test\": \"deno test\" }\n}\n",
            ),
            (
                "src/calc.ts",
                "export function compute(cents: number): number {\n  return cents * 0.2;\n}\n",
            ),
            (
                "src/other.ts",
                "export function compute(x: number): number {\n  return x + 1;\n}\nexport function otherFn(x: number): number {\n  return x * 2;\n}\n",
            ),
            (
                "src/calc_test.ts",
                "import * as calc from './calc.ts';\nDeno.test('vat', () => {\n  calc.compute(100);\n});\n",
            ),
            (
                "src/report.test.ts",
                "import { compute } from './calc.ts';\nDeno.test('report', () => {\n  compute(50);\n});\n",
            ),
            (
                "src/other_test.ts",
                "import { otherFn } from './other.ts';\nDeno.test('other', () => {\n  otherFn(1);\n});\n",
            ),
            ("src/third_test.ts", "Deno.test('third', () => {});\n"),
            ("src/fourth_test.ts", "Deno.test('fourth', () => {});\n"),
        ]);

        let calc = dir.path().join("src/calc.ts");
        let orig = fs::read_to_string(&calc).unwrap();
        fs::write(&calc, orig.replace("cents * 0.2", "cents / 5")).unwrap();

        // Auto-detected `deno test` selects both namespace-imported `src/calc_test.ts`
        // and graph-connected `src/report.test.ts`, skipping unrelated tests.
        let auto_plan = plan_for(&workspace, None, false);
        let r = &auto_plan.runners[0];
        assert_eq!(r.runner, Kind::DenoTest);
        assert_eq!(
            r.mode,
            Mode::Subset,
            "reasons: {:?}, tests: {:?}",
            r.reasons
                .iter()
                .map(|reason| (reason.code, &reason.message))
                .collect::<Vec<_>>(),
            r.tests.iter().map(|t| &t.id).collect::<Vec<_>>()
        );
        assert_eq!(
            r.steps[0].argv,
            ["deno", "test", "src/calc_test.ts", "src/report.test.ts"]
        );

        // Trailing `-- <script args>` stay after the selected test file arguments.
        let with_args = plan_for(
            &workspace,
            Some(&["deno", "test", "--allow-env", "--", "--port=8080"]),
            false,
        );
        assert_eq!(with_args.runners[0].mode, Mode::Subset);
        assert_eq!(
            with_args.runners[0].steps[0].argv,
            [
                "deno",
                "test",
                "--allow-env",
                "src/calc_test.ts",
                "src/report.test.ts",
                "--",
                "--port=8080"
            ]
        );
    }

    #[test]
    fn dart_and_deno_config_and_harness_changes_fall_back_to_full_suite() {
        // Dart/Flutter config & harness fallbacks.
        let (ddir, dws) = git_repo(&[
            ("pubspec.yaml", "name: cfg_dart\nversion: 1.0.0\n"),
            ("pubspec.lock", "packages: {}\n"),
            ("build.yaml", "targets:\n  $default: {}\n"),
            ("analysis_options.yaml", "linter:\n  rules: []\n"),
            (
                "test/flutter_test_config.dart",
                "Future<void> testExecutable(Future<void> Function() main) => main();\n",
            ),
            ("lib/calc.dart", "int calc(int x) => x + 1;\n"),
            (
                "test/calc_test.dart",
                "import 'package:cfg_dart/calc.dart';\nvoid main() { test('c', () => calc(1)); }\n",
            ),
            ("test/b_test.dart", "void main() { test('b', () {}); }\n"),
            ("test/c_test.dart", "void main() { test('c', () {}); }\n"),
        ]);
        for (rel, updated, expected_code) in [
            (
                "pubspec.yaml",
                "name: cfg_dart\nversion: 1.0.1\n",
                "workspace-config",
            ),
            ("pubspec.lock", "packages:\n  demo: {}\n", "lockfile"),
            (
                "build.yaml",
                "targets:\n  $default:\n    builders: {}\n",
                "workspace-config",
            ),
            (
                "analysis_options.yaml",
                "linter:\n  rules:\n    - avoid_print\n",
                "workspace-config",
            ),
            (
                "test/flutter_test_config.dart",
                "Future<void> testExecutable(Future<void> Function() main) async { await main(); }\n",
                "test-config",
            ),
        ] {
            let p = ddir.path().join(rel);
            let orig = fs::read_to_string(&p).unwrap();
            fs::write(&p, updated).unwrap();
            let planned = plan_for(&dws, None, false);
            assert_eq!(planned.runners[0].mode, Mode::Full, "{rel} must fall back");
            assert!(
                planned.runners[0]
                    .reasons
                    .iter()
                    .any(|reason| reason.code == expected_code && reason.message.contains(rel)),
                "{rel}: {:?}",
                planned.runners[0]
                    .reasons
                    .iter()
                    .map(|r| (r.code, &r.message))
                    .collect::<Vec<_>>()
            );
            fs::write(&p, orig).unwrap();
        }

        // Deno config & harness fallbacks.
        let (ndir, nws) = git_repo(&[
            (
                "deno.json",
                "{\n  \"compilerOptions\": { \"strict\": true }\n}\n",
            ),
            ("deno.jsonc", "// config\n{}\n"),
            ("deno.lock", "{\n  \"version\": \"4\"\n}\n"),
            ("import_map.json", "{\n  \"imports\": {}\n}\n"),
            ("test_setup.ts", "export const ready = true;\n"),
            (
                "src/calc.ts",
                "export function calc(x: number) { return x + 1; }\n",
            ),
            (
                "src/calc_test.ts",
                "import { calc } from './calc.ts';\nDeno.test('c', () => { calc(1); });\n",
            ),
            ("src/b_test.ts", "Deno.test('b', () => {});\n"),
            ("src/c_test.ts", "Deno.test('c', () => {});\n"),
        ]);
        for (rel, updated, expected_code) in [
            (
                "deno.json",
                "{\n  \"compilerOptions\": { \"strict\": false }\n}\n",
                "workspace-config",
            ),
            ("deno.jsonc", "// updated\n{}\n", "workspace-config"),
            ("deno.lock", "{\n  \"version\": \"5\"\n}\n", "lockfile"),
            (
                "import_map.json",
                "{\n  \"imports\": { \"@app/\": \"./src/\" }\n}\n",
                "workspace-config",
            ),
            (
                "test_setup.ts",
                "export const ready = false;\n",
                "test-config",
            ),
        ] {
            let p = ndir.path().join(rel);
            let orig = fs::read_to_string(&p).unwrap();
            fs::write(&p, updated).unwrap();
            let planned = plan_for(&nws, Some(&["deno", "test"]), false);
            assert_eq!(planned.runners[0].mode, Mode::Full, "{rel} must fall back");
            assert!(
                planned.runners[0]
                    .reasons
                    .iter()
                    .any(|reason| reason.code == expected_code && reason.message.contains(rel)),
                "{rel}: {:?}",
                planned.runners[0]
                    .reasons
                    .iter()
                    .map(|r| (r.code, &r.message))
                    .collect::<Vec<_>>()
            );
            fs::write(&p, orig).unwrap();
        }
    }

    #[test]
    fn dart_and_deno_explicit_target_and_filter_args_preserve_base_command() {
        let (dir, workspace) = git_repo(&[
            ("pubspec.yaml", "name: keep_args\nversion: 1.0.0\n"),
            ("deno.json", "{}\n"),
            ("lib/calc.dart", "int calc(int x) => x + 1;\n"),
            (
                "test/calc_test.dart",
                "import 'package:keep_args/calc.dart';\nvoid main() { test('c', () => calc(1)); }\n",
            ),
            (
                "test/other_test.dart",
                "void main() { test('o', () {}); }\n",
            ),
            (
                "src/calc.ts",
                "export function calc(x: number) { return x + 1; }\n",
            ),
            (
                "src/calc_test.ts",
                "import { calc } from './calc.ts';\nDeno.test('c', () => { calc(1); });\n",
            ),
            ("src/other_test.ts", "Deno.test('o', () => {});\n"),
        ]);
        fs::write(
            dir.path().join("lib/calc.dart"),
            "int calc(int x) => x + 2;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/calc.ts"),
            "export function calc(x: number) { return x + 2; }\n",
        )
        .unwrap();

        for (cmd, expected_flag) in [
            (
                &["dart", "test", "test/other_test.dart"][..],
                "test/other_test.dart",
            ),
            (&["flutter", "test", "--name", "widget"][..], "--name"),
            (&["flutter", "test", "-t", "smoke"][..], "-t"),
            (
                &["deno", "test", "src/other_test.ts"][..],
                "src/other_test.ts",
            ),
            (&["deno", "test", "--filter", "vat"][..], "--filter"),
            (
                &["deno", "test", "--ignore=src/slow_test.ts"][..],
                "--ignore=src/slow_test.ts",
            ),
        ] {
            let planned = plan_for(&workspace, Some(cmd), false);
            let r = &planned.runners[0];
            assert_eq!(r.mode, Mode::Command, "{cmd:?} must keep command as given");
            assert_eq!(r.reasons[0].code, "command-selects");
            assert!(
                r.reasons[0].message.contains(expected_flag),
                "{cmd:?}: {}",
                r.reasons[0].message
            );
            assert_eq!(r.steps[0].argv, cmd);
        }

        // Verify Dart & Deno tallies parse passes, failures, zero-ran, and load errors.
        let deno_fail = crate::runners::tally(
            Kind::DenoTest,
            "ERRORS\nvat fails => ./src/calc_test.ts:2:6\n\nFAILED | 2 passed | 1 failed | 1 ignored (15ms)\n",
            "",
        );
        assert!(deno_fail.known);
        assert_eq!((deno_fail.ran, deno_fail.ignored), (3, 1));
        assert_eq!(deno_fail.failed, ["vat fails"]);
        assert!(!deno_fail.no_tests_matched);
        let deno_zero = crate::runners::tally(Kind::DenoTest, "", "error: No test modules found\n");
        assert!(deno_zero.no_tests_matched);

        let dart_fail = crate::runners::tally(
            Kind::DartTest,
            "00:01 +2 ~1 -1: test/calc_test.dart: computes tax [E]\n00:01 +2 ~1 -1: Some tests failed.\n",
            "",
        );
        assert!(dart_fail.known);
        assert_eq!((dart_fail.ran, dart_fail.ignored), (3, 1));
        assert_eq!(dart_fail.failed, ["test/calc_test.dart: computes tax"]);
        let dart_load_err = crate::runners::tally(
            Kind::DartTest,
            "00:00 +0 -1: loading test/broken_test.dart [E]\n00:00 +0 -1: Some tests failed.\n",
            "",
        );
        assert_eq!(dart_load_err.errors, 1);
        assert!(!dart_load_err.no_tests_matched);
        let dart_cr = crate::runners::tally(
            Kind::DartTest,
            "00:00 +1: test/calc_test.dart\r00:01 +2: All tests passed!\r",
            "",
        );
        assert!(dart_cr.known);
        assert_eq!(dart_cr.ran, 2);
        assert!(dart_cr.failed.is_empty());
    }

    #[test]
    fn dart_part_mirrors_support_and_custom_discovery_configs_behave_safely() {
        let git = |cwd: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(cwd)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        // 1. Dart `part` / `part of` compilation units link edits in part files to tests;
        //    benign `dart_test.yaml` keeps subsetting; custom `paths:`/`filename:` falls back;
        //    `dart:mirrors` and `test/support/*.dart` fall back conservatively.
        let (dir, workspace) = git_repo(&[
            ("pubspec.yaml", "name: part_demo\nversion: 1.0.0\n"),
            ("dart_test.yaml", "concurrency: 4\n"),
            ("lib/calc.dart", "library calc;\npart 'calc_part.dart';\n"),
            (
                "lib/calc_part.dart",
                "part of 'calc.dart';\nint vat(int c) => c ~/ 5;\n",
            ),
            ("test/support/helpers.dart", "int helper() => 1;\n"),
            (
                "test/calc_test.dart",
                "import 'package:part_demo/calc.dart';\nvoid main() { test('v', () => vat(10)); }\n",
            ),
            ("test/b_test.dart", "void main() { test('b', () {}); }\n"),
            ("test/c_test.dart", "void main() { test('c', () {}); }\n"),
        ]);
        let part_path = dir.path().join("lib/calc_part.dart");
        let orig_part = fs::read_to_string(&part_path).unwrap();
        fs::write(&part_path, orig_part.replace("c ~/ 5", "c ~/ 4")).unwrap();

        let planned = plan_for(&workspace, None, false);
        assert_eq!(planned.runners[0].mode, Mode::Subset);
        assert_eq!(
            planned.runners[0].steps[0].argv,
            ["dart", "test", "test/calc_test.dart"]
        );

        // Custom `paths:` in `dart_test.yaml` forces full suite even for a normal lib edit.
        let cfg_path = dir.path().join("dart_test.yaml");
        fs::write(&cfg_path, "paths:\n  - test/unit\n").unwrap();
        git(dir.path(), &["add", "dart_test.yaml"]);
        git(dir.path(), &["commit", "-m", "custom dart paths"]);
        let custom_dart = plan_for(&workspace, None, false);
        assert_eq!(custom_dart.runners[0].mode, Mode::Full);
        assert!(
            custom_dart.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config" && r.message.contains("dart_test.yaml"))
        );

        // Revert custom paths, test `dart:mirrors` guard and `test/support/*.dart` fallback.
        fs::write(&cfg_path, "concurrency: 4\n").unwrap();
        fs::write(
            dir.path().join("lib/reflect.dart"),
            "import 'dart:mirrors';\nvoid probe() {}\n",
        )
        .unwrap();
        git(dir.path(), &["add", "dart_test.yaml", "lib/reflect.dart"]);
        git(dir.path(), &["commit", "-m", "add mirrors"]);
        let mirrors_plan = plan_for(&workspace, None, false);
        assert_eq!(mirrors_plan.runners[0].mode, Mode::Full);
        assert!(
            mirrors_plan.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "dynamic-import" && r.message.contains("dart:mirrors"))
        );

        fs::write(&part_path, &orig_part).unwrap();
        fs::remove_file(dir.path().join("lib/reflect.dart")).unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-m", "remove mirrors"]);
        fs::write(
            dir.path().join("test/support/helpers.dart"),
            "int helper() => 2;\n",
        )
        .unwrap();
        let support_plan = plan_for(&workspace, None, false);
        assert_eq!(support_plan.runners[0].mode, Mode::Full);
        assert!(
            support_plan.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config" && r.message.contains("test/support/helpers.dart"))
        );

        // 2. Deno multi-line `preload` config reference & custom `test.exclude` guard.
        let (ndir, nws) = git_repo(&[
            (
                "deno.jsonc",
                "{\n  // preload helper\n  \"preload\": [\n    \"./helpers/boot.ts\",\n  ],\n}\n",
            ),
            ("helpers/boot.ts", "export const booted = true;\n"),
            (
                "src/calc.ts",
                "export function calc(x: number) { return x + 1; }\n",
            ),
            (
                "src/calc_test.ts",
                "import { calc } from './calc.ts';\nDeno.test('c', () => { calc(1); });\n",
            ),
            ("src/b_test.ts", "Deno.test('b', () => {});\n"),
            ("src/c_test.ts", "Deno.test('c', () => {});\n"),
        ]);
        let boot = ndir.path().join("helpers/boot.ts");
        let orig_boot = fs::read_to_string(&boot).unwrap();
        fs::write(&boot, "export const booted = false;\n").unwrap();
        let preload_plan = plan_for(&nws, Some(&["deno", "test"]), false);
        assert_eq!(preload_plan.runners[0].mode, Mode::Full);
        assert!(
            preload_plan.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config" && r.message.contains("deno.jsonc"))
        );
        fs::write(&boot, orig_boot).unwrap();

        fs::write(
            ndir.path().join("deno.jsonc"),
            "{\n  \"test\": {\n    \"exclude\": [\"src/b_test.ts\"],\n  },\n}\n",
        )
        .unwrap();
        git(ndir.path(), &["add", "deno.jsonc"]);
        git(ndir.path(), &["commit", "-m", "deno test exclude"]);
        fs::write(
            ndir.path().join("src/calc.ts"),
            "export function calc(x: number) { return x + 2; }\n",
        )
        .unwrap();
        let deno_excl = plan_for(&nws, Some(&["deno", "test"]), false);
        assert_eq!(deno_excl.runners[0].mode, Mode::Full);
        assert!(
            deno_excl.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config" && r.message.contains("deno.jsonc"))
        );

        // 3. Regression guard: `test/support/*.rb` must still trigger fallback for Ruby RSpec.
        let (rdir, rws) = git_repo(&[
            (".rspec", "--format documentation\n"),
            ("test/support/helper.rb", "module Helper; end\n"),
            ("lib/calc.rb", "class Calc; def add(a); a + 1; end; end\n"),
            (
                "spec/calc_spec.rb",
                "require_relative '../lib/calc'\nRSpec.describe Calc do\n  it 'adds' do\n    expect(Calc.new.add(1)).to eq(2)\n  end\nend\n",
            ),
            ("spec/b_spec.rb", "RSpec.describe 'B' do; it('b') {}; end\n"),
            ("spec/c_spec.rb", "RSpec.describe 'C' do; it('c') {}; end\n"),
        ]);
        fs::write(
            rdir.path().join("test/support/helper.rb"),
            "module Helper; def x; 1; end; end\n",
        )
        .unwrap();
        let rb_plan = plan_for(&rws, None, false);
        assert_eq!(rb_plan.runners[0].mode, Mode::Full);
        assert!(
            rb_plan.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config" && r.message.contains("test/support/helper.rb"))
        );
    }

    fn step_lines(plan: &RunnerPlan) -> Vec<String> {
        plan.steps.iter().map(|step| step.argv.join(" ")).collect()
    }

    fn reason_lines(plan: &RunnerPlan) -> Vec<String> {
        plan.reasons
            .iter()
            .map(|reason| format!("{}: {}", reason.code, reason.message))
            .collect()
    }

    #[test]
    fn go_subsets_skip_what_go_test_dot_dot_dot_skips() {
        let test = |package: &str, name: &str| {
            format!("package {package}\n\nimport \"testing\"\n\nfunc {name}(t *testing.T) {{}}\n")
        };
        let files: Vec<(&str, String)> = vec![
            ("go.mod", "module example.com/demo\n\ngo 1.22\n".into()),
            ("p1/p_test.go", test("p1", "TestP1")),
            ("p2/p_test.go", test("p2", "TestP2")),
            ("p2/_skip_test.go", test("p2", "TestSkip")),
            ("p3/p_test.go", test("p3", "TestP3")),
            ("p4/p_test.go", test("p4", "TestP4")),
            ("p5/p_test.go", test("p5", "TestP5")),
            ("p6/p_test.go", test("p6", "TestP6")),
            ("p7/p_test.go", test("p7", "TestP7")),
            ("p8/p_test.go", test("p8", "TestP8")),
            ("p9/p_test.go", test("p9", "TestP9")),
            ("_examples/demo/demo_test.go", test("demo", "TestDemo")),
            ("testdata/fix/fix_test.go", test("fix", "TestFix")),
            ("vendor/example.com/v/v_test.go", test("v", "TestVendor")),
            (
                "tools/go.mod",
                "module example.com/tools\n\ngo 1.22\n".into(),
            ),
            ("tools/gen/gen_test.go", test("gen", "TestGen")),
            ("tools/lint/lint_test.go", test("lint", "TestLint")),
            ("tools/fmt/fmt_test.go", test("fmt", "TestFmt")),
        ];
        let refs: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let (dir, workspace) = git_repo(&refs);
        for (file, _) in &files {
            // Every test file but the untouched packages' own.
            let untouched = (file.ends_with("/p_test.go") && *file != "p1/p_test.go")
                || file.starts_with("tools/lint/")
                || file.starts_with("tools/fmt/");
            if file.ends_with("_test.go") && !untouched {
                let path = dir.path().join(file);
                let text = fs::read_to_string(&path).unwrap();
                fs::write(&path, text.replace("T) {}", "T) { _ = 1 }")).unwrap();
            }
        }
        // `go test ./...` from the root runs p1 only: it skips `_` and `.`
        // names, testdata, vendor and the nested tools module.
        let p = plan_for(&workspace, Some(&["go", "test", "./..."]), false);
        let runner = &p.runners[0];
        assert_eq!(runner.mode, Mode::Subset, "{:?}", reason_lines(runner));
        assert_eq!(step_lines(runner), ["go test -v ./p1 -run ^(TestP1)$"]);
        // Detected without a command, the nested module is its own runner.
        let detected = plan_for(&workspace, None, false);
        let lines: Vec<(String, Vec<String>)> = detected
            .runners
            .iter()
            .map(|runner| (runner.root.clone(), step_lines(runner)))
            .collect();
        assert_eq!(
            lines,
            [
                (
                    String::new(),
                    vec!["go test -v ./p1 -run ^(TestP1)$".to_owned()]
                ),
                (
                    "tools".to_owned(),
                    vec!["go test -v ./gen -run ^(TestGen)$".to_owned()]
                ),
            ]
        );
    }

    #[test]
    fn selected_paths_reach_glob_and_regex_runners_escaped() {
        let (dir, workspace) = git_repo(&[
            ("package.json", "{\"name\":\"pages\"}\n"),
            (
                "src/lib/fmt.js",
                "export function fmt(id) { return '#' + id; }\n",
            ),
            (
                "src/pages/[id]/page.js",
                "import { fmt } from '../../lib/fmt';\nexport function page(id) { return fmt(id); }\n",
            ),
            (
                "src/pages/[id]/page.test.js",
                "import { page } from './page';\ntest('page', () => page(1));\n",
            ),
            (
                "src/lib/fmt.test.js",
                "import { fmt } from './fmt';\ntest('fmt', () => fmt(2));\n",
            ),
            ("src/lib/other.test.js", "test('other', () => {});\n"),
            ("src/lib/more.test.js", "test('more', () => {});\n"),
            ("src/lib/extra.test.js", "test('extra', () => {});\n"),
            ("src/lib/spare.test.js", "test('spare', () => {});\n"),
        ]);
        fs::write(
            dir.path().join("src/lib/fmt.js"),
            "export function fmt(id) { return '#' + (id === 1 ? 'one' : id); }\n",
        )
        .unwrap();
        // Jest and Playwright read each argument as a regular expression; a
        // path with a syntax character other than `.` is escaped.
        let jest = plan_for(&workspace, Some(&["jest"]), false);
        assert_eq!(
            jest.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&jest.runners[0])
        );
        assert_eq!(
            step_lines(&jest.runners[0]),
            [r"jest src/lib/fmt.test.js src/pages/\[id\]/page\.test\.js"]
        );
        let playwright = plan_for(&workspace, Some(&["playwright", "test"]), false);
        assert_eq!(
            step_lines(&playwright.runners[0]),
            [r"playwright test src/lib/fmt.test.js src/pages/\[id\]/page\.test\.js"]
        );
        // `node --test` expands globs in its arguments (Node 21+), and older
        // versions do not, so no escaping works for every version: the
        // command runs as given.
        let node = plan_for(&workspace, Some(&["node", "--test"]), false);
        let runner = &node.runners[0];
        assert_ne!(runner.mode, Mode::Subset, "{:?}", step_lines(runner));
        assert_eq!(step_lines(runner), ["node --test"]);
        assert!(
            runner
                .reasons
                .iter()
                .any(|reason| reason.code == "glob-path"
                    && reason.message.contains("src/pages/[id]/page.test.js")),
            "{:?}",
            reason_lines(runner)
        );
        // Vitest and Bun match plain substrings, so paths pass as they are.
        let vitest = plan_for(&workspace, Some(&["vitest", "run"]), false);
        assert_eq!(
            step_lines(&vitest.runners[0]),
            ["vitest run src/lib/fmt.test.js src/pages/[id]/page.test.js"]
        );
    }

    #[test]
    fn pytest_addopts_that_narrow_the_suite_keep_the_command_as_given() {
        let sources = [
            ("app/__init__.py", ""),
            ("app/api.py", "def call():\n    return 1\n"),
            (
                "tests/integration/test_api.py",
                "from app.api import call\n\n\ndef test_call():\n    assert call() == 1\n",
            ),
            (
                "tests/unit/test_other.py",
                "def test_one():\n    assert 1\n\n\ndef test_two():\n    assert 2\n\n\ndef test_three():\n    assert 3\n",
            ),
        ];
        let cases = [
            (
                "pytest.ini",
                "[pytest]\naddopts = -q -p no:cacheprovider\n",
                None,
            ),
            (
                "pytest.ini",
                "[pytest]\naddopts = -q --ignore=tests/integration\n",
                Some("--ignore=tests/integration in pytest.ini addopts"),
            ),
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\naddopts = \"--ignore-glob=tests/integration/*\"\n",
                Some("--ignore-glob=tests/integration/* in pyproject.toml addopts"),
            ),
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\naddopts = [\"--deselect\", \"tests/integration/test_api.py::test_call\"]\n",
                Some("--deselect in pyproject.toml addopts"),
            ),
            (
                "setup.cfg",
                "[tool:pytest]\naddopts =\n    -q\n    --ignore tests/integration\n",
                Some("--ignore in setup.cfg addopts"),
            ),
            (
                "tox.ini",
                "[pytest]\naddopts = -k 'not slow'\n",
                Some("-k in tox.ini addopts"),
            ),
            (
                "pytest.ini",
                "[pytest]\naddopts = tests/unit\n",
                Some("tests/unit in pytest.ini addopts"),
            ),
        ];
        for (config, text, selects) in cases {
            let mut files = sources.to_vec();
            files.push((config, text));
            let (dir, workspace) = git_repo(&files);
            fs::write(dir.path().join("app/api.py"), "def call():\n    return 2\n").unwrap();
            let p = plan_for(&workspace, Some(&["pytest"]), false);
            let runner = &p.runners[0];
            match selects {
                None => assert_eq!(
                    runner.mode,
                    Mode::Subset,
                    "{config}: {:?}",
                    reason_lines(runner)
                ),
                Some(selects) => {
                    assert_eq!(
                        runner.mode,
                        Mode::Command,
                        "{config} {text:?} ran {:?}",
                        step_lines(runner)
                    );
                    assert_eq!(step_lines(runner), ["pytest"]);
                    assert_eq!(runner.reasons[0].code, "command-selects");
                    assert_eq!(
                        runner.reasons[0].message,
                        format!("the command already selects tests ({selects})")
                    );
                }
            }
        }
    }

    /// The plan for one change to a committed repository: `(mode, steps,
    /// reasons)` of its first runner.
    fn plan_change(
        files: &[(&str, &str)],
        change: (&str, &str, &str),
        command: Option<&[&str]>,
    ) -> (Mode, Vec<String>, Vec<String>) {
        let (dir, workspace) = git_repo(files);
        let (file, from, to) = change;
        let path = dir.path().join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{file} lacks {from}");
        fs::write(&path, text.replacen(from, to, 1)).unwrap();
        let plan = plan_for(&workspace, command, false);
        let runner = &plan.runners[0];
        (runner.mode, step_lines(runner), reason_lines(runner))
    }

    #[test]
    fn class_filters_fall_back_where_a_class_could_run_tests_they_miss() {
        const POM: &str = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>com.acme</groupId>\n  <artifactId>billing</artifactId>\n  <version>1</version>\n</project>\n";
        let tax = "package com.acme;\n\npublic class Tax {\n    public int vat(int cents) {\n        return cents / 5;\n    }\n}\n";
        let nested = "package com.acme;\n\nimport org.junit.jupiter.api.Nested;\nimport org.junit.jupiter.api.Test;\n\nclass TaxTest {\n    @Test\n    void works() {\n        new Tax().vat(0);\n    }\n\n    @Nested\n    class Rounding {\n        @Test\n        void rounds() {\n            new Tax().vat(1);\n        }\n    }\n}\n";
        let plain = |name: &str| {
            format!(
                "package com.acme;\n\nimport org.junit.jupiter.api.Test;\n\nclass {name} {{\n    @Test\n    void works() {{}}\n}}\n"
            )
        };
        let (a, b) = (plain("ATest"), plain("BTest"));
        let maven = |pom: &str| -> Vec<(String, String)> {
            [
                ("pom.xml", pom),
                ("src/main/java/com/acme/Tax.java", tax),
                ("src/test/java/com/acme/TaxTest.java", nested),
                ("src/test/java/com/acme/ATest.java", a.as_str()),
                ("src/test/java/com/acme/BTest.java", b.as_str()),
            ]
            .iter()
            .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
            .collect()
        };
        let run = |files: Vec<(String, String)>, change: (&str, &str, &str)| {
            let files: Vec<(&str, &str)> = files
                .iter()
                .map(|(path, body)| (path.as_str(), body.as_str()))
                .collect();
            plan_change(&files, change, None)
        };
        let tax_change = (
            "src/main/java/com/acme/Tax.java",
            "cents / 5",
            "cents / 5 + 0",
        );

        // Surefire before 3.0.0-M6 drops @Nested classes from `-Dtest=Outer`;
        // Maven picks the version when the POM does not pin it.
        let (mode, _, reasons) = run(maven(POM), tax_change);
        assert_eq!(mode, Mode::Full);
        assert_eq!(
            reasons,
            [
                "ambiguous-filter: src/test/java/com/acme/TaxTest.java: TaxTest holds nested test classes, and pom.xml does not pin maven-surefire-plugin 3.0.0-M6 or later, the first to run the @Nested classes of a class -Dtest names"
            ]
        );
        let pinned = POM.replace(
            "</project>",
            "  <build><plugins><plugin>\n    <artifactId>maven-surefire-plugin</artifactId>\n    <version>3.2.5</version>\n  </plugin></plugins></build>\n</project>",
        );
        let (mode, steps, _) = run(maven(&pinned), tax_change);
        assert_eq!(mode, Mode::Subset);
        assert_eq!(steps, ["mvn test -Dtest=com.acme.TaxTest"]);
        // `-Dtest` overrides the POM's own includes and excludes.
        let excluding = pinned.replace(
            "<version>3.2.5</version>",
            "<version>3.2.5</version>\n    <configuration><excludes><exclude>**/BTest.java</exclude></excludes></configuration>",
        );
        let (mode, _, reasons) = run(maven(&excluding), tax_change);
        assert_eq!(mode, Mode::Full);
        assert_eq!(
            reasons,
            ["test-config: pom.xml configures Surefire's excludes, which -Dtest overrides"]
        );

        // Gradle runs a class whose tests it inherits, whatever its name.
        let kotlin_base = "package com.acme\n\nimport kotlin.test.Test\n\nopen class BaseChecks {\n    @Test\n    fun works() {\n        Tax().vat(0)\n    }\n}\n";
        let kotlin_test = |name: &str| {
            format!(
                "package com.acme\n\nimport kotlin.test.Test\n\nclass {name} {{\n    @Test\n    fun works() {{}}\n}}\n"
            )
        };
        let (c, d) = (kotlin_test("CTest"), kotlin_test("DTest"));
        let gradle = vec![
            (
                "settings.gradle.kts".to_owned(),
                "rootProject.name = \"billing\"\n".to_owned(),
            ),
            (
                "build.gradle.kts".to_owned(),
                "plugins { kotlin(\"jvm\") version \"2.0.0\" }\n".to_owned(),
            ),
            (
                "src/main/kotlin/com/acme/Tax.kt".to_owned(),
                "package com.acme\n\nclass Tax {\n    fun vat(cents: Int): Int = cents / 5\n}\n"
                    .to_owned(),
            ),
            (
                "src/test/kotlin/com/acme/BaseChecks.kt".to_owned(),
                kotlin_base.to_owned(),
            ),
            (
                "src/test/kotlin/com/acme/TaxBehaviour.kt".to_owned(),
                "package com.acme\n\nclass TaxBehaviour : BaseChecks()\n".to_owned(),
            ),
            ("src/test/kotlin/com/acme/CTest.kt".to_owned(), c),
            ("src/test/kotlin/com/acme/DTest.kt".to_owned(), d),
        ];
        let (mode, _, reasons) = run(
            gradle,
            (
                "src/main/kotlin/com/acme/Tax.kt",
                "cents / 5",
                "cents / 5 + 0",
            ),
        );
        assert_eq!(mode, Mode::Full);
        assert_eq!(
            reasons,
            [
                "ambiguous-filter: src/test/kotlin/com/acme/TaxBehaviour.kt names the test class BaseChecks and runs no test Justless can select by class, so it may inherit tests"
            ]
        );

        // A C# file with two namespaces does not say which one a class is in.
        let csproj = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Microsoft.NET.Test.Sdk\" Version=\"17.8.0\" />\n    <PackageReference Include=\"xunit\" Version=\"2.6.0\" />\n  </ItemGroup>\n</Project>\n";
        let fact = |namespace: &str, class: &str| {
            format!(
                "using Xunit;\n\nnamespace {namespace};\n\npublic class {class}\n{{\n    [Fact]\n    public void Works() {{ }}\n}}\n"
            )
        };
        let two_namespaces = "using Xunit;\n\nnamespace Acme.One\n{\n    public class CalcTests\n    {\n        [Fact]\n        public void Adds() { Assert.Equal(2, new Acme.Calc().Add(1, 1)); }\n    }\n}\n\nnamespace Acme.Two\n{\n    public class Helper { }\n}\n";
        let one_namespace = "using Xunit;\nusing Acme;\n\nnamespace Acme.Tests;\n\npublic class CalcTests\n{\n    [Fact]\n    public void Adds() { Assert.Equal(2, new Calc().Add(1, 1)); }\n}\n";
        let dotnet = |project: &str, calc_tests: &str| {
            vec![
                ("src/App/App.csproj".to_owned(), "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n".to_owned()),
                ("src/App/Calc.cs".to_owned(), "namespace Acme;\n\npublic class Calc\n{\n    public int Add(int a, int b) => a + b;\n}\n".to_owned()),
                ("tests/App.Tests/App.Tests.csproj".to_owned(), project.to_owned()),
                ("tests/App.Tests/CalcTests.cs".to_owned(), calc_tests.to_owned()),
                ("tests/App.Tests/ATests.cs".to_owned(), fact("Acme.Tests", "ATests")),
                ("tests/App.Tests/BTests.cs".to_owned(), fact("Acme.Tests", "BTests")),
            ]
        };
        let calc_change = ("src/App/Calc.cs", "a + b", "b + a");
        let (mode, steps, _) = run(dotnet(csproj, one_namespace), calc_change);
        assert_eq!(mode, Mode::Subset);
        assert_eq!(
            steps,
            [
                "dotnet test tests/App.Tests/App.Tests.csproj --filter FullyQualifiedName~Acme.Tests.CalcTests"
            ]
        );
        let (mode, _, reasons) = run(dotnet(csproj, two_namespaces), calc_change);
        assert_eq!(mode, Mode::Full);
        assert_eq!(
            reasons,
            [
                "ambiguous-filter: tests/App.Tests/CalcTests.cs: Justless cannot write CalcTests as a dotnet test filter that selects only it"
            ]
        );
        // Microsoft.Testing.Platform reads `--filter` by framework, or not at all.
        let platform = csproj.replace(
            "<ItemGroup>",
            "<PropertyGroup><EnableMSTestRunner>true</EnableMSTestRunner></PropertyGroup>\n  <ItemGroup>",
        );
        let (mode, _, reasons) = run(dotnet(&platform, one_namespace), calc_change);
        assert_eq!(mode, Mode::Full);
        assert_eq!(
            reasons,
            [
                "test-config: tests/App.Tests/App.Tests.csproj runs its tests on Microsoft.Testing.Platform, whose filter options depend on the test framework"
            ]
        );
    }

    #[test]
    fn class_filters_escape_their_names_and_name_files_they_select() {
        assert_eq!(regex_escaped("Calc.Tests"), r"Calc\.Tests");
        assert_eq!(
            regex_escaped("a+b(c)|[d]{e}^$*?\\"),
            r"a\+b\(c\)\|\[d\]\{e\}\^\$\*\?\\"
        );
        assert_eq!(plural_noun("test class"), "test classes");
        assert_eq!(plural_noun("test file"), "test files");
        assert_eq!(
            abstract_types(
                "public abstract class BaseTest {\n}\nabstract class Shared<T> : Base\nclass Plain {}\n"
            ),
            ["BaseTest", "Shared"]
        );
        assert!(dotnet_build_file("App.csproj"));
        assert!(dotnet_build_file("Directory.Packages.props"));
        assert!(dotnet_build_file("NuGet.Config"));
        assert!(!dotnet_build_file("Calc.cs"));
        assert!(dotnet_test_config("ci.runsettings"));
        assert!(dotnet_test_config("xunit.runner.json"));
        assert!(!dotnet_test_config("appsettings.json"));
    }

    #[test]
    fn gradle_class_argv_places_tests_after_task_not_option_value() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("build.gradle"), "plugins {}\n").unwrap();
        let ws = Workspace {
            root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_path_buf(),
        };
        let index = Index::open(&ws).unwrap();
        let base = vec![
            "./gradlew".to_owned(),
            "--project-cache-dir".to_owned(),
            "test".to_owned(),
            "test".to_owned(),
        ];
        let runner = crate::runners::detect(&ws, &index, Some(&base))
            .unwrap()
            .pop()
            .unwrap();
        let argv = class_argv(&runner, &["com.acme.TaxTest".to_owned()]);
        assert_eq!(
            argv,
            [
                "./gradlew",
                "--project-cache-dir",
                "test",
                "test",
                "--tests",
                "com.acme.TaxTest"
            ]
        );
    }

    fn canonical_git_repo(
        files: &[(&str, &str)],
    ) -> (tempfile::TempDir, std::path::PathBuf, Workspace) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "-A"]);
        run_git(&["commit", "-qm", "init"]);
        let workspace = Workspace::discover(Some(&root)).unwrap();
        (dir, root, workspace)
    }

    fn commit_all(root: &Path, msg: &str) {
        for args in [&["add", "-A"][..], &["commit", "-qm", msg][..]] {
            let status = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    #[test]
    fn js_tsconfig_path_aliases_select_subset_through_barrels_and_preserve_fallbacks() {
        let (_dir, root, workspace) = canonical_git_repo(&[
            ("package.json", r#"{"devDependencies":{"vitest":"2.0.0"}}"#),
            (
                "tsconfig.base.json",
                "{\n  // shared alias config\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"],\n    },\n  }\n}\n",
            ),
            (
                "tsconfig.json",
                "{\n  \"extends\": \"./tsconfig.base.json\",\n}\n",
            ),
            (
                "src/services/orders.ts",
                "export function computeOrder(n: number) {\n  return n * 2;\n}\n",
            ),
            (
                "src/services/index.ts",
                "export * from '@/services/orders';\n",
            ),
            (
                "tests/orders.test.ts",
                "import { computeOrder } from '@/services';\ntest('orders', () => { computeOrder(5); });\n",
            ),
            ("tests/a.test.ts", "test('a', () => {});\n"),
            ("tests/b.test.ts", "test('b', () => {});\n"),
            ("tests/c.test.ts", "test('c', () => {});\n"),
        ]);

        let orders = root.join("src/services/orders.ts");
        let orig_orders = fs::read_to_string(&orders).unwrap();
        fs::write(&orders, orig_orders.replace("n * 2", "n * 3")).unwrap();

        let subset = plan_for(&workspace, Some(&["vitest", "run"]), false);
        assert_eq!(
            subset.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&subset.runners[0])
        );
        assert_eq!(
            step_lines(&subset.runners[0]),
            ["vitest run tests/orders.test.ts"]
        );

        // Unconfigured alias (removing tsconfig.json while barrel uses relative re-export)
        // must fall back conservatively with `barrel-reexport`.
        fs::write(&orders, &orig_orders).unwrap();
        fs::remove_file(root.join("tsconfig.json")).unwrap();
        fs::write(
            root.join("src/services/index.ts"),
            "export * from './orders';\n",
        )
        .unwrap();
        commit_all(&root, "remove tsconfig");
        fs::write(&orders, orig_orders.replace("n * 2", "n * 4")).unwrap();
        let unconfigured = plan_for(&workspace, Some(&["vitest", "run"]), false);
        assert_eq!(unconfigured.runners[0].mode, Mode::Full);
        assert!(
            unconfigured.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "barrel-reexport"),
            "{:?}",
            reason_lines(&unconfigured.runners[0])
        );

        // Restore tsconfig.json, add an unresolved re-export to the barrel -> must fall back.
        fs::write(&orders, &orig_orders).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            "{\"extends\":\"./tsconfig.base.json\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/services/index.ts"),
            "export * from '@/services/orders';\nexport * from '@/missing';\n",
        )
        .unwrap();
        commit_all(&root, "unresolved barrel reexport");
        fs::write(&orders, orig_orders.replace("n * 2", "n * 5")).unwrap();
        let unresolved = plan_for(&workspace, Some(&["vitest", "run"]), false);
        assert_eq!(unresolved.runners[0].mode, Mode::Full);
        assert!(
            unresolved.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "barrel-reexport" && r.message.contains("@/missing")),
            "{:?}",
            reason_lines(&unresolved.runners[0])
        );
    }

    #[test]
    fn go_multiline_test_signatures_select_exact_run_filter_and_keep_unsafe_signatures_wide() {
        let (_dir, root, workspace) = canonical_git_repo(&[
            ("go.mod", "module example.com/shop\n\ngo 1.22\n"),
            (
                "cart/cart_test.go",
                concat!(
                    "package cart\n\n",
                    "import \"testing\"\n\n",
                    "func TestComputeTotal(\n",
                    "\tt *testing.T,\n",
                    ") {\n",
                    "\t_ = t\n",
                    "}\n\n",
                    "func TestBlankParam(\n",
                    "\t// comment before param\n",
                    "\t_ *testing.T, // trailing comment\n",
                    ") {\n",
                    "\t_ = 1\n",
                    "}\n\n",
                    "func TestUntouched(t *testing.T) {}\n",
                    "func TestOtherA(t *testing.T) {}\n",
                    "func TestOtherB(t *testing.T) {}\n",
                    "func TestOtherC(t *testing.T) {}\n",
                ),
            ),
            (
                "helpers/helpers_test.go",
                concat!(
                    "package helpers\n\n",
                    "import \"testing\"\n\n",
                    "func TestCommentFake(\n",
                    "\t// t *testing.T\n",
                    "\tx int,\n",
                    ") {\n",
                    "\t_ = x\n",
                    "}\n\n",
                    "func TestTwoParams(\n",
                    "\tt *testing.T,\n",
                    "\textra int,\n",
                    ") {\n",
                    "\t_, _ = t, extra\n",
                    "}\n\n",
                    "func TestWithReturn(\n",
                    "\tt *testing.T,\n",
                    ") error {\n",
                    "\t_ = t\n",
                    "\treturn nil\n",
                    "}\n\n",
                    "type Suite struct{}\n\n",
                    "func (s *Suite) TestSuiteMethod(\n",
                    "\tt *testing.T,\n",
                    ") {\n",
                    "\t_ = t\n",
                    "}\n\n",
                    "func TestPlain(t *testing.T) {}\n",
                ),
            ),
        ]);

        // Edit both multi-line top-level tests: must select exact `-run` regex, NOT whole `./cart`.
        let cart_test = root.join("cart/cart_test.go");
        let orig_cart = fs::read_to_string(&cart_test).unwrap();
        fs::write(
            &cart_test,
            orig_cart
                .replace("_ = t", "t.Log(\"total\")")
                .replace("_ = 1", "_ = 2"),
        )
        .unwrap();
        let planned = plan_for(&workspace, Some(&["go", "test", "./..."]), false);
        let runner = &planned.runners[0];
        assert_eq!(runner.mode, Mode::Subset, "{:?}", reason_lines(runner));
        assert_eq!(
            step_lines(runner),
            ["go test -v ./cart -run ^(TestBlankParam|TestComputeTotal)$"]
        );

        // Verify unsafe signatures are NEVER accepted as top-level `-run` tests.
        let index = Index::open(&workspace).unwrap();
        let mut texts = Texts::new(&workspace);
        let check = |texts: &mut Texts, sym: &str| {
            let def = index
                .definitions
                .iter()
                .find(|d| name(d) == sym)
                .unwrap_or_else(|| panic!("missing def {sym}"));
            is_go_top_level_test(texts, def)
        };
        assert!(check(&mut texts, "TestComputeTotal"));
        assert!(check(&mut texts, "TestBlankParam"));
        assert!(!check(&mut texts, "TestCommentFake"));
        assert!(!check(&mut texts, "TestTwoParams"));
        assert!(!check(&mut texts, "TestWithReturn"));
        assert!(!check(&mut texts, "Suite::TestSuiteMethod"));

        // Editing a malformed/helper TestTwoParams widens its package safely.
        fs::write(&cart_test, &orig_cart).unwrap();
        let helpers_test = root.join("helpers/helpers_test.go");
        let orig_helpers = fs::read_to_string(&helpers_test).unwrap();
        fs::write(
            &helpers_test,
            orig_helpers.replace("_, _ = t, extra", "_ = extra"),
        )
        .unwrap();
        let wide = plan_for(&workspace, Some(&["go", "test", "./..."]), false);
        assert_eq!(
            wide.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&wide.runners[0])
        );
        assert_eq!(step_lines(&wide.runners[0]), ["go test -v ./helpers"]);
    }

    #[test]
    fn python_transitive_init_reexports_select_reaching_pytest_tests_and_fall_back_on_dynamic_patterns()
     {
        let (_dir, root, workspace) = canonical_git_repo(&[
            ("pyproject.toml", "[project]\nname = \"demo\"\n"),
            (
                "pkg/__init__.py",
                concat!(
                    "\"\"\"Docstring mentioning importlib and from .fake import *.\"\"\"\n",
                    "from .sub import *\n",
                    "__all__ = [\n",
                    "    \"changed_fn\",\n",
                    "    \"TAX_RATE\",\n",
                    "]\n",
                ),
            ),
            (
                "pkg/sub/__init__.py",
                "from .mod import *\nfrom .constants import TAX_RATE\n",
            ),
            ("pkg/sub/mod.py", "def changed_fn(x):\n    return x + 1\n"),
            ("pkg/sub/constants.py", "TAX_RATE = 20\n"),
            (
                "aliaspkg/__init__.py",
                "from . import impl\npublic_fn = impl.compute_alias\n",
            ),
            (
                "aliaspkg/impl.py",
                "def compute_alias(x):\n    return x * 3\n",
            ),
            (
                "tests/test_pkg.py",
                concat!(
                    "from pkg import (\n",
                    "    changed_fn,\n",
                    ")\n\n",
                    "FUNCS = [changed_fn]\n\n",
                    "def test_public():\n",
                    "    assert FUNCS[0](1) == 2\n",
                ),
            ),
            (
                "tests/test_alias.py",
                concat!(
                    "from aliaspkg import public_fn\n\n",
                    "HANDLERS = [public_fn]\n\n",
                    "def test_alias():\n",
                    "    assert HANDLERS[0](2) == 6\n",
                ),
            ),
            (
                "tests/test_const.py",
                "from pkg import TAX_RATE\n\n\ndef test_rate():\n    assert TAX_RATE == 20\n",
            ),
            ("tests/test_o1.py", "def test_o1():\n    assert True\n"),
            ("tests/test_o2.py", "def test_o2():\n    assert True\n"),
            ("tests/test_o3.py", "def test_o3():\n    assert True\n"),
            ("tests/test_o4.py", "def test_o4():\n    assert True\n"),
        ]);

        // 1. Multi-hop `__init__.py` star re-export (`from .mod import *` -> `from .sub import *`)
        //    with static `__all__` and docstring mentioning `importlib` selects the `pkg` tests
        //    as a subset without falling back or pulling in `aliaspkg` / unrelated tests.
        let mod_path = root.join("pkg/sub/mod.py");
        let orig_mod = fs::read_to_string(&mod_path).unwrap();
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 2")).unwrap();
        let p = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(
            p.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p.runners[0])
        );
        assert_eq!(
            step_lines(&p.runners[0]),
            ["pytest tests/test_const.py tests/test_pkg.py"]
        );
        fs::write(&mod_path, &orig_mod).unwrap();

        // 2. Attribute re-export (`from . import impl; public_fn = impl.compute_alias`)
        //    selects ONLY `tests/test_alias.py` even without a direct call edge.
        let impl_path = root.join("aliaspkg/impl.py");
        let orig_impl = fs::read_to_string(&impl_path).unwrap();
        fs::write(&impl_path, orig_impl.replace("x * 3", "x * 4")).unwrap();
        let pa = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(
            pa.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&pa.runners[0])
        );
        assert_eq!(step_lines(&pa.runners[0]), ["pytest tests/test_alias.py"]);
        fs::write(&impl_path, &orig_impl).unwrap();

        // 3. Module-level constant re-exported transitively selects `tests/test_const.py`.
        let const_path = root.join("pkg/sub/constants.py");
        let orig_const = fs::read_to_string(&const_path).unwrap();
        fs::write(&const_path, "TAX_RATE = 25\n").unwrap();
        let pc = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(
            pc.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&pc.runners[0])
        );
        assert!(
            step_lines(&pc.runners[0])[0].contains("tests/test_const.py"),
            "{:?}",
            step_lines(&pc.runners[0])
        );
        fs::write(&const_path, &orig_const).unwrap();

        // 4. Dynamic `__all__` in `pkg/__init__.py` must fall back conservatively.
        let init_path = root.join("pkg/__init__.py");
        let orig_init = fs::read_to_string(&init_path).unwrap();
        fs::write(
            &init_path,
            "from .sub import changed_fn\n__all__ = [k for k in dir() if not k.startswith('_')]\n",
        )
        .unwrap();
        commit_all(&root, "dynamic __all__");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 3")).unwrap();
        let dyn_all = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(dyn_all.runners[0].mode, Mode::Full);
        assert!(
            dyn_all.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "dynamic-all"),
            "{:?}",
            reason_lines(&dyn_all.runners[0])
        );

        // 5. `importlib` in `pkg/__init__.py` must fall back conservatively.
        fs::write(&mod_path, &orig_mod).unwrap();
        fs::write(
            &init_path,
            "import importlib\nfrom .sub import changed_fn\n",
        )
        .unwrap();
        commit_all(&root, "importlib in init");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 4")).unwrap();
        let dyn_imp = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(dyn_imp.runners[0].mode, Mode::Full);
        assert!(
            dyn_imp.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "dynamic-import"),
            "{:?}",
            reason_lines(&dyn_imp.runners[0])
        );

        // 6. Unresolved star-import ambiguity in `pkg/__init__.py` must fall back conservatively.
        fs::write(&mod_path, &orig_mod).unwrap();
        fs::write(
            &init_path,
            "from .sub import changed_fn\nfrom .generated import *\n",
        )
        .unwrap();
        commit_all(&root, "unresolved star import");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 5")).unwrap();
        let star_ambig = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(star_ambig.runners[0].mode, Mode::Full);
        assert!(
            star_ambig.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "reexport"),
            "{:?}",
            reason_lines(&star_ambig.runners[0])
        );

        // 7. Non-test, non-`__init__.py` wildcard importer (`from pkg import *`) must fall back.
        fs::write(&mod_path, &orig_mod).unwrap();
        fs::write(&init_path, &orig_init).unwrap();
        fs::write(root.join("app_facade.py"), "from pkg import *\n").unwrap();
        commit_all(&root, "non-init star importer");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 6")).unwrap();
        let non_init_star = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(non_init_star.runners[0].mode, Mode::Full);
        assert!(
            non_init_star.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "reexport" && r.message.contains("app_facade.py")),
            "{:?}",
            reason_lines(&non_init_star.runners[0])
        );

        // 8. Shadowing star imports (`from .mod import *` + `from .shadow import *` both
        //    defining `changed_fn`) must fall back conservatively.
        fs::write(&mod_path, &orig_mod).unwrap();
        fs::remove_file(root.join("app_facade.py")).unwrap();
        fs::write(
            root.join("pkg/sub/shadow.py"),
            "def changed_fn(x):\n    return x\n",
        )
        .unwrap();
        fs::write(
            root.join("pkg/sub/__init__.py"),
            "from .mod import *\nfrom .shadow import *\n",
        )
        .unwrap();
        commit_all(&root, "shadowing star imports");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 7")).unwrap();
        let shadow = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(shadow.runners[0].mode, Mode::Full);
        assert!(
            shadow.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "reexport" && r.message.contains("both of which define")),
            "{:?}",
            reason_lines(&shadow.runners[0])
        );

        // 9. Cyclic `__init__.py` re-exports terminate cleanly without looping.
        fs::write(&mod_path, &orig_mod).unwrap();
        fs::remove_file(root.join("pkg/sub/shadow.py")).unwrap();
        fs::write(
            root.join("pkg/sub/__init__.py"),
            "from .mod import *\nfrom .. import *\n",
        )
        .unwrap();
        commit_all(&root, "cyclic init reexports");
        fs::write(&mod_path, orig_mod.replace("x + 1", "x + 8")).unwrap();
        let cyclic = plan_for(&workspace, Some(&["pytest"]), false);
        assert_eq!(
            cyclic.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&cyclic.runners[0])
        );
        assert!(
            step_lines(&cyclic.runners[0])[0].contains("tests/test_pkg.py"),
            "{:?}",
            step_lines(&cyclic.runners[0])
        );
        assert!(
            !step_lines(&cyclic.runners[0])[0].contains("tests/test_alias.py"),
            "{:?}",
            step_lines(&cyclic.runners[0])
        );
    }

    #[test]
    fn rust_cfg_test_attribute_and_header_parsing_handles_tricky_syntax() {
        for attr in [
            "cfg(test)",
            "cfg(all(test, unix))",
            "cfg(all(unix, all(test, not(miri))))",
            "cfg(any(all(test, unix), all(test, windows)))",
            "core::cfg(test)",
            "::std::cfg(all(test, feature = \"extra\"))",
            "cfg(/* unit */ test)",
            "cfg(all(test,))",
        ] {
            assert!(is_cfg_test_attr(attr), "expected cfg(test): {attr}");
        }
        for attr in [
            "cfg(not(test))",
            "cfg(all(unix, not(test)))",
            "cfg(any(test, feature = \"bench\"))",
            "cfg(any())",
            "cfg(all())",
            "cfg_attr(test, allow(dead_code))",
            "cfg(feature = \"test\")",
            "cfg(test_mode)",
            "cfg(test) extra",
            "cfg(test, unix)",
        ] {
            assert!(!is_cfg_test_attr(attr), "must NOT be cfg(test): {attr}");
        }

        assert_eq!(
            extract_path_attr("path = \"alt/custom.rs\"").as_deref(),
            Some("alt/custom.rs")
        );
        assert_eq!(
            extract_path_attr("path = r#\"alt/custom.rs\"#").as_deref(),
            Some("alt/custom.rs")
        );
        assert_eq!(extract_path_attr("cfg(test)"), None);

        let paths = find_external_rust_mod_paths(
            concat!(
                "// mod foo;\n",
                "const S: &str = \"mod foo;\";\n",
                "#[cfg(test)] fn f() {} #[path = \"alt/a.rs\"] pub mod foo;\n",
                "mod foo { pub fn inline() {} }\n",
                "pub mod bar;\n",
            ),
            "foo",
        );
        assert_eq!(paths, vec![Some("alt/a.rs".to_owned())]);
    }

    #[test]
    fn rust_cfg_test_module_containers_select_their_tests_and_keep_helper_only_modules_conservative()
     {
        let (_dir, root, workspace) = canonical_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub mod alpha;\n",
                    "pub mod other;\n",
                    "#[cfg(test)]\n",
                    "mod ext_unit_tests;\n",
                ),
            ),
            (
                "src/alpha.rs",
                concat!(
                    "pub fn calc(x: u32) -> u32 { x + 1 }\n",
                    "\n",
                    "#[cfg(test)]\n",
                    "mod test_helpers {\n",
                    "    use super::*;\n",
                    "    pub(crate) fn fixture() -> u32 { calc(1) }\n",
                    "}\n",
                    "\n",
                    "#[cfg(test)]\n",
                    "pub(crate) mod shared_tests {\n",
                    "    use super::*;\n",
                    "    pub(crate) fn make_val() -> u32 { calc(6) }\n",
                    "    #[test]\n",
                    "    fn local_shared() { assert_eq!(make_val(), 7); }\n",
                    "}\n",
                    "\n",
                    "#[cfg(test)]\n",
                    "pub(crate) mod leaky_tests {\n",
                    "    use super::*;\n",
                    "    pub(crate) fn leaky_val() -> u32 { calc(2) }\n",
                    "    #[test]\n",
                    "    fn local_leaky() { assert_eq!(leaky_val(), 3); }\n",
                    "}\n",
                    "\n",
                    "#[cfg(any(test, feature = \"extra\"))]\n",
                    "mod mixed_cfg {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn mixed_t() { assert_eq!(calc(0), 1); }\n",
                    "}\n",
                ),
            ),
            (
                "src/other.rs",
                concat!(
                    "#[cfg(test)]\n",
                    "fn orphan_leaky_caller() -> u32 { crate::alpha::leaky_tests::leaky_val() }\n",
                    "\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn uses_shared() { assert_eq!(crate::alpha::shared_tests::make_val(), 7); }\n",
                    "    #[test] fn pad_1() { assert_eq!(1, 1); }\n",
                    "    #[test] fn pad_2() { assert_eq!(2, 2); }\n",
                    "    #[test] fn pad_3() { assert_eq!(3, 3); }\n",
                    "    #[test] fn pad_4() { assert_eq!(4, 4); }\n",
                    "    #[test] fn pad_5() { assert_eq!(5, 5); }\n",
                    "    #[test] fn pad_6() { assert_eq!(6, 6); }\n",
                    "    #[test] fn pad_7() { assert_eq!(7, 7); }\n",
                    "    #[test] fn pad_8() { assert_eq!(8, 8); }\n",
                    "    #[test] fn pad_9() { assert_eq!(9, 9); }\n",
                    "}\n",
                ),
            ),
            (
                "src/ext_unit_tests.rs",
                concat!(
                    "#[test]\n",
                    "fn ext_file_test() { assert_eq!(crate::alpha::calc(4), 5); }\n",
                ),
            ),
        ]);

        let alpha = root.join("src/alpha.rs");
        let orig_alpha = fs::read_to_string(&alpha).unwrap();

        // 1. Adding a new `#[cfg(test)] mod tests { ... }` block with tests selects its
        //    tests as a subset with NO false `no-tests` fallback.
        let with_tests = format!(
            "{orig_alpha}\n#[cfg(test)]\nmod tests {{\n    use super::*;\n    #[test]\n    fn added_one() {{ assert_eq!(calc(1), 2); }}\n    #[test]\n    fn added_two() {{ assert_eq!(calc(2), 3); }}\n}}\n"
        );
        fs::write(&alpha, &with_tests).unwrap();
        let added = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &added.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert!(
            r.steps[0].names.get("demo").is_some_and(|names| {
                names.contains(&"alpha::tests::added_one".to_owned())
                    && names.contains(&"alpha::tests::added_two".to_owned())
                    && names.len() == 2
            }),
            "{:?}",
            r.steps[0].names
        );

        // Commit `mod tests` so we can test module-scope vs single-test edits cleanly.
        commit_all(&root, "add alpha::tests");

        // 2. Editing module-scope `use` inside `#[cfg(test)] mod tests { ... }` selects
        //    EVERY test inside `mod tests` without falling back.
        fs::write(
            &alpha,
            with_tests.replacen(
                "mod tests {\n    use super::*;",
                "mod tests {\n    use super::calc;",
                1,
            ),
        )
        .unwrap();
        let mod_edit = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &mod_edit.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert!(
            r.steps[0].names.get("demo").is_some_and(|names| {
                names.contains(&"alpha::tests::added_one".to_owned())
                    && names.contains(&"alpha::tests::added_two".to_owned())
                    && names.len() == 2
            }),
            "{:?}",
            r.steps[0].names
        );

        // 3. Editing ONLY a single `#[test] fn added_one()` inside `mod tests` selects
        //    ONLY `added_one` (does NOT widen to all tests in `mod tests`).
        fs::write(
            &alpha,
            with_tests.replacen("calc(1), 2", "calc(1), 1 + 1", 1),
        )
        .unwrap();
        let single = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &single.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(
            r.steps[0].names.get("demo").map(Vec::as_slice),
            Some(&["alpha::tests::added_one".to_owned()][..])
        );

        // 4. Editing a `#[cfg(test)] mod test_helpers { ... }` block with ZERO `#[test]`
        //    functions stays conservative and falls back to the full suite.
        fs::write(
            &alpha,
            with_tests.replacen(
                "mod test_helpers {\n    use super::*;",
                "mod test_helpers {\n    use super::calc;",
                1,
            ),
        )
        .unwrap();
        let helper_only = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &helper_only.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests" && reason.message.contains("test_helpers")),
            "{:?}",
            reason_lines(r)
        );

        // 5. Editing module-scope `use` inside `#[cfg(test)] pub(crate) mod shared_tests`
        //    runs BOTH its own test AND external tests calling its `pub(crate)` helper.
        fs::write(
            &alpha,
            with_tests.replacen(
                "pub(crate) mod shared_tests {\n    use super::*;",
                "pub(crate) mod shared_tests {\n    use super::calc;",
                1,
            ),
        )
        .unwrap();
        let shared = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &shared.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert!(
            r.steps[0].names.get("demo").is_some_and(|names| {
                names.contains(&"alpha::shared_tests::local_shared".to_owned())
                    && names.contains(&"other::tests::uses_shared".to_owned())
            }),
            "{:?}",
            r.steps[0].names
        );

        // 6. External untested caller of a helper inside `#[cfg(test)] mod leaky_tests`
        //    still falls back conservatively (in-module test must not hide it).
        fs::write(
            &alpha,
            with_tests.replacen(
                "pub(crate) mod leaky_tests {\n    use super::*;",
                "pub(crate) mod leaky_tests {\n    use super::calc;",
                1,
            ),
        )
        .unwrap();
        let leaky = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &leaky.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests" && reason.message.contains("leaky_val")),
            "{:?}",
            reason_lines(r)
        );

        // 7. Non-strict `#[cfg(any(test, feature = "extra"))]` is NOT treated as a
        //    test-only container and stays conservative.
        fs::write(
            &alpha,
            with_tests.replacen(
                "mod mixed_cfg {\n    use super::*;",
                "mod mixed_cfg {\n    use super::calc;",
                1,
            ),
        )
        .unwrap();
        let mixed_cfg = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &mixed_cfg.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests" && reason.message.contains("mixed_cfg")),
            "{:?}",
            reason_lines(r)
        );
        fs::write(&alpha, &with_tests).unwrap();

        // 8. Editing a file-backed `#[cfg(test)] mod ext_unit_tests;` selects the tests
        //    inside `src/ext_unit_tests.rs` as a subset.
        let lib = root.join("src/lib.rs");
        let orig_lib = fs::read_to_string(&lib).unwrap();
        fs::write(
            &lib,
            orig_lib.replace(
                "#[cfg(test)]\nmod ext_unit_tests;",
                "#[cfg(all(test, not(miri)))]\nmod ext_unit_tests;",
            ),
        )
        .unwrap();
        let ext_mod = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &ext_mod.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(
            r.steps[0].names.get("demo").map(Vec::as_slice),
            Some(&["ext_unit_tests::ext_file_test".to_owned()][..])
        );
    }

    #[test]
    fn rust_file_backed_mod_declarations_select_backing_tests_and_preserve_conservative_fallbacks()
    {
        let (_dir, root, workspace) = canonical_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub mod other;\n",
                    "pub mod nested;\n",
                    "pub mod mixed;\n",
                    "pub mod reexporter;\n",
                    "#[path = \"alt/v1.rs\"]\n",
                    "pub mod custom;\n",
                ),
            ),
            (
                "src/other.rs",
                concat!(
                    "pub fn helper() -> u32 { 9 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn helper_ok() { assert_eq!(super::helper(), 9); }\n",
                    "    #[test] fn pad_1() { assert_eq!(1, 1); }\n",
                    "    #[test] fn pad_2() { assert_eq!(2, 2); }\n",
                    "    #[test] fn pad_3() { assert_eq!(3, 3); }\n",
                    "    #[test] fn pad_4() { assert_eq!(4, 4); }\n",
                    "    #[test] fn pad_5() { assert_eq!(5, 5); }\n",
                    "    #[test] fn pad_6() { assert_eq!(6, 6); }\n",
                    "    #[test] fn pad_7() { assert_eq!(7, 7); }\n",
                    "    #[test] fn pad_8() { assert_eq!(8, 8); }\n",
                    "    #[test] fn pad_9() { assert_eq!(9, 9); }\n",
                    "    #[test] fn pad_10() { assert_eq!(10, 10); }\n",
                    "}\n",
                ),
            ),
            (
                "src/nested/mod.rs",
                concat!(
                    "pub mod child;\n",
                    "pub fn top() -> u32 { child::leaf() + 1 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn top_ok() { assert_eq!(super::top(), 3); }\n",
                    "}\n",
                ),
            ),
            (
                "src/nested/child.rs",
                concat!(
                    "pub fn leaf() -> u32 { 2 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn leaf_ok() { assert_eq!(super::leaf(), 2); }\n",
                    "}\n",
                ),
            ),
            (
                "src/mixed.rs",
                concat!(
                    "pub fn tested() -> u32 { 1 }\n",
                    "pub fn untested() -> u32 { 2 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn tested_ok() { assert_eq!(super::tested(), 1); }\n",
                    "}\n",
                ),
            ),
            (
                "src/reexporter.rs",
                concat!(
                    "pub use crate::other::helper;\n",
                    "pub fn own() -> u32 { 1 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn own_ok() { assert_eq!(super::own(), 1); }\n",
                    "}\n",
                ),
            ),
            (
                "src/alt/v1.rs",
                concat!(
                    "pub fn ver() -> u32 { 1 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn v1_ok() { assert_eq!(super::ver(), 1); }\n",
                    "}\n",
                ),
            ),
            (
                "src/alt/v2.rs",
                concat!(
                    "pub fn ver() -> u32 { 2 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test] fn v2_ok() { assert_eq!(super::ver(), 2); }\n",
                    "}\n",
                ),
            ),
        ]);

        let lib = root.join("src/lib.rs");
        let orig_lib = fs::read_to_string(&lib).unwrap();

        // 1. Adding a new file-backed `pub mod foo;` backed by a tested `src/foo.rs`
        //    selects `foo`'s tests as a subset (no false `no-tests` for `foo` or `foo::tests`).
        fs::write(
            root.join("src/foo.rs"),
            concat!(
                "pub fn compute(x: u32) -> u32 { x + 1 }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test] fn checks_compute() { assert_eq!(super::compute(2), 3); }\n",
                "}\n",
            ),
        )
        .unwrap();
        let lib_with_foo = format!("{orig_lib}pub mod foo;\n");
        fs::write(&lib, &lib_with_foo).unwrap();
        let added_foo = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &added_foo.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(
            r.steps[0].names.get("demo").map(Vec::as_slice),
            Some(&["foo::tests::checks_compute".to_owned()][..])
        );

        // 2. Commit `foo.rs` + an integration test calling `demo::foo::compute`, then
        //    edit ONLY `pub mod foo;` in `src/lib.rs`: must select BOTH unit & integration tests.
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("tests/ext.rs"),
            "#[test]\nfn checks_foo_ext() { assert_eq!(demo::foo::compute(5), 6); }\n",
        )
        .unwrap();
        commit_all(&root, "add foo and integration test");

        fs::write(
            &lib,
            lib_with_foo.replace("pub mod foo;", "#[allow(dead_code)]\npub mod foo;"),
        )
        .unwrap();
        let edited_foo = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_foo.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(
            r.steps[0].names.get("demo").map(Vec::as_slice),
            Some(&["foo::tests::checks_compute".to_owned()][..])
        );
        assert_eq!(
            r.steps[0].names.get("ext").map(Vec::as_slice),
            Some(&["checks_foo_ext".to_owned()][..])
        );

        // 3. Editing a directory module `pub mod nested;` selects tests across both
        //    `src/nested/mod.rs` and `src/nested/child.rs`.
        fs::write(
            &lib,
            lib_with_foo.replace("pub mod nested;", "#[allow(dead_code)]\npub mod nested;"),
        )
        .unwrap();
        let edited_nested = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_nested.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert!(
            r.steps[0].names.get("demo").is_some_and(|names| {
                names.contains(&"nested::tests::top_ok".to_owned())
                    && names.contains(&"nested::child::tests::leaf_ok".to_owned())
            }),
            "{:?}",
            r.steps[0].names
        );

        // 4. Adding a new file-backed `pub mod untested;` backed by an UNTESTED
        //    `src/untested.rs` falls back conservatively with `no-tests`.
        fs::write(
            root.join("src/untested.rs"),
            "pub fn orphan() -> u32 { 42 }\n",
        )
        .unwrap();
        let lib_with_untested = format!("{lib_with_foo}pub mod untested;\n");
        fs::write(&lib, &lib_with_untested).unwrap();
        let added_untested = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &added_untested.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests" && reason.message.contains("untested")),
            "{:?}",
            reason_lines(r)
        );

        // 5. Editing an EXISTING `pub mod untested;` backed by an UNTESTED
        //    `src/untested.rs` falls back conservatively with `no-tests`.
        commit_all(&root, "add untested module");
        fs::write(
            &lib,
            lib_with_untested.replace(
                "pub mod untested;",
                "#[allow(dead_code)]\npub mod untested;",
            ),
        )
        .unwrap();
        let edited_untested = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_untested.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests" && reason.message.contains("untested")),
            "{:?}",
            reason_lines(r)
        );

        // 6. Editing an EXISTING `pub mod mixed;` whose backing file has BOTH tested
        //    and untested items still falls back conservatively on `mixed::untested`.
        fs::write(
            &lib,
            lib_with_untested.replace("pub mod mixed;", "mod mixed;"),
        )
        .unwrap();
        let edited_mixed = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_mixed.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "no-tests"
                    && reason.message.contains("mixed::untested")),
            "{:?}",
            reason_lines(r)
        );

        // 7. Editing an EXISTING `pub mod reexporter;` whose backing file re-exports
        //    external items via `pub use` falls back conservatively (`reexport`).
        fs::write(
            &lib,
            lib_with_untested.replace("pub mod reexporter;", "mod reexporter;"),
        )
        .unwrap();
        let edited_reexport = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_reexport.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "reexport" && reason.message.contains("reexporter")),
            "{:?}",
            reason_lines(r)
        );

        // 8. Changing `#[path = "..."]` on an existing `pub mod custom;` falls back
        //    conservatively (`module-path`) because the old backing module cannot be traced.
        fs::write(
            &lib,
            lib_with_untested.replace("#[path = \"alt/v1.rs\"]", "#[path = \"alt/v2.rs\"]"),
        )
        .unwrap();
        let edited_path = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &edited_path.runners[0];
        assert_eq!(r.mode, Mode::Full, "{:?}", step_lines(r));
        assert!(
            r.reasons
                .iter()
                .any(|reason| reason.code == "module-path" && reason.message.contains("custom")),
            "{:?}",
            reason_lines(r)
        );
    }

    #[test]
    fn mocha_selects_subset_respects_mocharc_and_falls_back_on_config_and_helpers() {
        let (dir, workspace) = git_repo(&[
            (
                "package.json",
                r#"{"scripts":{"test":"mocha --require ./test/setup.js"}}"#,
            ),
            ("tsconfig.json", r#"{"compilerOptions":{"strict":true}}"#),
            ("babel.config.js", "module.exports = {};\n"),
            (".babelrc", "{}\n"),
            ("test/setup.js", "global.SETUP_DONE = true;\n"),
            (
                "test/helpers/db.js",
                "export function makeDb() { return {}; }\n",
            ),
            ("test/fixtures/order.json", "{\"id\":1}\n"),
            ("test/support/env.js", "export const ENV = 'test';\n"),
            ("test/hooks.js", "export const mochaHooks = {};\n"),
            ("test/bootstrap.js", "export const booted = true;\n"),
            (
                "test/utils.js",
                "export function fmt(x) { return String(x); }\n",
            ),
            ("scripts/custom_hook.js", "global.CUSTOM = true;\n"),
            (
                "src/tax.js",
                "export function vat(n) {\n  return n / 5;\n}\n",
            ),
            ("src/other.js", "export function noop() {\n  return 1;\n}\n"),
            (
                "src/order.js",
                "export function price(n) {\n  return n * 2;\n}\n",
            ),
            (
                "test/tax.test.js",
                "import { vat } from '../src/tax.js';\ndescribe('tax', () => {\n  it('computes vat', () => {\n    vat(10);\n  });\n});\n",
            ),
            (
                "test/other.test.js",
                "import { noop } from '../src/other.js';\ndescribe('other', () => {\n  it('runs', () => {\n    noop();\n  });\n});\n",
            ),
            (
                "test/order.js",
                "import { price } from '../src/order.js';\ndescribe('order', () => {\n  it('prices', () => {\n    price(5);\n  });\n});\n",
            ),
            (
                "test/third.test.js",
                "describe('third', () => {\n  it('ok', () => {});\n});\n",
            ),
            (
                "test/nested/deep.test.js",
                "import { vat } from '../../src/tax.js';\ndescribe('deep', () => {\n  it('deep vat', () => {\n    vat(20);\n  });\n});\n",
            ),
        ]);

        // 1. Direct mocha, npx/yarn/pnpm/bunx mocha, and npm test subset cleanly;
        //    non-recursive default excludes `test/nested/deep.test.js`!
        let tax = dir.path().join("src/tax.js");
        let orig_tax = fs::read_to_string(&tax).unwrap();
        fs::write(&tax, orig_tax.replace("n / 5", "n * 0.2")).unwrap();

        let direct = plan_for(&workspace, Some(&["mocha", "--reporter", "spec"]), false);
        assert_eq!(direct.runners[0].runner, Kind::Mocha);
        assert_eq!(direct.runners[0].mode, Mode::Subset);
        assert_eq!(
            direct.runners[0].steps[0].argv,
            ["mocha", "--reporter", "spec", "test/tax.test.js"]
        );

        let via_yarn = plan_for(&workspace, Some(&["yarn", "mocha", "--bail"]), false);
        assert_eq!(via_yarn.runners[0].runner, Kind::Mocha);
        assert_eq!(via_yarn.runners[0].mode, Mode::Subset);
        assert_eq!(
            via_yarn.runners[0].steps[0].argv,
            ["yarn", "mocha", "--bail", "test/tax.test.js"]
        );

        // `-r` / `--require` inserts `--` so yargs never swallows the selected test file.
        let with_req = plan_for(
            &workspace,
            Some(&["npx", "mocha", "-r", "./scripts/custom_hook.js"]),
            false,
        );
        assert_eq!(with_req.runners[0].runner, Kind::Mocha);
        assert_eq!(with_req.runners[0].mode, Mode::Subset);
        assert_eq!(
            with_req.runners[0].steps[0].argv,
            [
                "npx",
                "mocha",
                "-r",
                "./scripts/custom_hook.js",
                "--",
                "test/tax.test.js"
            ]
        );

        // `npm test` resolves `package.json` `scripts.test`.
        let via_npm = plan_for(&workspace, Some(&["npm", "test"]), false);
        assert_eq!(via_npm.runners[0].runner, Kind::Mocha);
        assert_eq!(via_npm.runners[0].mode, Mode::Subset);
        assert_eq!(
            via_npm.runners[0].steps[0].argv,
            [
                "node_modules/.bin/mocha",
                "--require",
                "./test/setup.js",
                "--",
                "test/tax.test.js"
            ]
        );

        // With `--recursive`, `test/nested/deep.test.js` IS collected too.
        let rec = plan_for(&workspace, Some(&["mocha", "--recursive"]), false);
        assert_eq!(rec.runners[0].mode, Mode::Subset);
        assert_eq!(
            rec.runners[0].steps[0].argv,
            [
                "mocha",
                "--recursive",
                "test/nested/deep.test.js",
                "test/tax.test.js"
            ]
        );

        // Filtering / positional flags keep the command as given (`Mode::Command`).
        let grep = plan_for(&workspace, Some(&["mocha", "--grep", "vat"]), false);
        assert_eq!(grep.runners[0].mode, Mode::Command);
        let pos = plan_for(&workspace, Some(&["mocha", "test/tax.test.js"]), false);
        assert_eq!(pos.runners[0].mode, Mode::Command);
        let watch = plan_for(&workspace, Some(&["mocha", "--watch"]), false);
        assert_eq!(watch.runners[0].mode, Mode::Full);
        assert_eq!(watch.runners[0].reasons[0].code, "unknown-runner");

        fs::write(&tax, &orig_tax).unwrap();

        // 2. Plain Mocha test file `test/order.js` (with `describe`/`it`, not a helper)
        //    is selected when `src/order.js` changes.
        let order = dir.path().join("src/order.js");
        let orig_order = fs::read_to_string(&order).unwrap();
        fs::write(&order, orig_order.replace("n * 2", "n * 3")).unwrap();
        let order_p = plan_for(&workspace, Some(&["mocha"]), false);
        assert_eq!(order_p.runners[0].mode, Mode::Subset);
        assert_eq!(order_p.runners[0].steps[0].argv, ["mocha", "test/order.js"]);
        fs::write(&order, &orig_order).unwrap();

        // 3. Modifying `--require` setup file (even outside `test/`), helpers, fixtures,
        //    non-`.test.` support files, or JS/TS/Babel configs falls back to full suite.
        let custom_hook = dir.path().join("scripts/custom_hook.js");
        let orig_hook = fs::read_to_string(&custom_hook).unwrap();
        fs::write(&custom_hook, "global.CUSTOM = false;\n").unwrap();
        let hook_p = plan_for(
            &workspace,
            Some(&["mocha", "--require", "./scripts/custom_hook.js"]),
            false,
        );
        assert_eq!(hook_p.runners[0].mode, Mode::Full);
        assert_eq!(hook_p.runners[0].reasons[0].code, "test-config");
        fs::write(&custom_hook, orig_hook).unwrap();

        for (rel, expected_code) in [
            ("test/setup.js", "test-config"),
            ("test/helpers/db.js", "test-config"),
            ("test/fixtures/order.json", "test-config"),
            ("test/support/env.js", "test-config"),
            ("test/hooks.js", "test-config"),
            ("test/bootstrap.js", "test-config"),
            ("test/utils.js", "test-config"),
            ("package.json", "workspace-config"),
            ("tsconfig.json", "workspace-config"),
            ("babel.config.js", "workspace-config"),
            (".babelrc", "workspace-config"),
        ] {
            let path = dir.path().join(rel);
            let orig = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{orig}\n")).unwrap();
            let p = plan_for(&workspace, Some(&["mocha"]), false);
            assert_eq!(
                p.runners[0].mode,
                Mode::Full,
                "{rel} edit must fall back to full suite: {:?}",
                reason_lines(&p.runners[0])
            );
            assert!(
                p.runners[0].reasons.iter().any(|r| r.code == expected_code),
                "{rel} expected {expected_code}, got {:?}",
                reason_lines(&p.runners[0])
            );
            fs::write(&path, orig).unwrap();
        }

        // 4. `.mocharc.json` edit falls back to full suite; committed `.mocharc.json`
        //    with `spec` scopes selection cleanly; `.mocharc.js` falls back conservatively.
        let mocharc_json = dir.path().join(".mocharc.json");
        fs::write(&mocharc_json, r#"{"spec":"test/nested/**/*.test.js"}"#).unwrap();
        let rc_dirty = plan_for(&workspace, Some(&["mocha"]), false);
        assert_eq!(rc_dirty.runners[0].mode, Mode::Full);
        assert_eq!(rc_dirty.runners[0].reasons[0].code, "test-config");

        commit_all(dir.path(), "add mocharc.json");
        fs::write(&tax, orig_tax.replace("n / 5", "n * 0.25")).unwrap();
        // Only 1 test matches `test/nested/**/*.test.js`, so 1/1 = 100% -> too-broad,
        // add a second nested test so 1/2 = 50% -> Subset with ONLY nested spec!
        fs::write(
            dir.path().join("test/nested/second.test.js"),
            "describe('second', () => { it('ok', () => {}); });\n",
        )
        .unwrap();
        commit_all(dir.path(), "add second nested test");
        fs::write(&tax, orig_tax.replace("n / 5", "n * 0.3")).unwrap();
        let rc_scoped = plan_for(&workspace, Some(&["mocha"]), false);
        assert_eq!(rc_scoped.runners[0].mode, Mode::Subset);
        assert_eq!(
            rc_scoped.runners[0].steps[0].argv,
            ["mocha", "test/nested/deep.test.js"]
        );

        // Dynamic `.mocharc.js` takes precedence and forces conservative full suite.
        fs::write(
            dir.path().join(".mocharc.js"),
            "module.exports = { spec: 'test/**/*.test.js' };\n",
        )
        .unwrap();
        commit_all(dir.path(), "add dynamic mocharc.js");
        fs::write(&tax, orig_tax.replace("n / 5", "n * 0.4")).unwrap();
        let dynamic_rc = plan_for(&workspace, Some(&["mocha"]), false);
        assert_eq!(dynamic_rc.runners[0].mode, Mode::Full);
        assert!(
            dynamic_rc.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config")
        );
    }

    #[test]
    fn minitest_selects_rails_and_rake_subsets_and_falls_back_on_helpers_config_and_schema() {
        let (dir, workspace) = git_repo(&[
            ("Gemfile", "gem 'rails'\ngem 'minitest'\n"),
            ("Gemfile.lock", "GEM\n  specs:\n    rails (7.1.0)\n"),
            (
                "Rakefile",
                "require_relative 'config/application'\nRails.application.load_tasks\n",
            ),
            (".ruby-version", "3.3.0\n"),
            ("bin/rails", "#!/usr/bin/env ruby\n"),
            (
                "config/routes.rb",
                "Rails.application.routes.draw do\n  resources :orders\nend\n",
            ),
            ("db/schema.rb", "ActiveRecord::Schema.define do\nend\n"),
            ("db/structure.sql", "CREATE TABLE orders (id integer);\n"),
            ("test/test_helper.rb", "require 'rails/test_help'\n"),
            (
                "test/application_system_test_case.rb",
                "class ApplicationSystemTestCase < ActionDispatch::SystemTestCase\nend\n",
            ),
            ("test/support/auth.rb", "module AuthHelper\nend\n"),
            ("test/fixtures/orders.yml", "one:\n  total: 10\n"),
            ("test/factories/orders.rb", "# factories\n"),
            ("test/custom_util.rb", "module CustomUtil\nend\n"),
            (
                "app/models/order.rb",
                "class Order\n  def total(x)\n    x + 1\n  end\nend\n",
            ),
            (
                "app/models/user.rb",
                "class User\n  def active?\n    true\n  end\nend\n",
            ),
            (
                "app/controllers/orders_controller.rb",
                "class OrdersController\n  def index\n    Order.new.total(1)\n  end\nend\n",
            ),
            (
                "lib/foo/bar.rb",
                "module Foo\n  class Bar\n    def calc(n)\n      n * 2\n    end\n  end\nend\n",
            ),
            (
                "test/models/order_test.rb",
                "require 'test_helper'\nclass OrderTest < ActiveSupport::TestCase\n  def test_total\n    assert_equal 2, Order.new.total(1)\n  end\nend\n",
            ),
            (
                "test/models/user_test.rb",
                "require 'test_helper'\nclass UserTest < ActiveSupport::TestCase\n  def test_active\n    assert User.new.active?\n  end\nend\n",
            ),
            (
                "test/controllers/orders_controller_test.rb",
                "require 'test_helper'\nclass OrdersControllerTest < ActionDispatch::IntegrationTest\n  def test_index\n    get orders_url\n  end\nend\n",
            ),
            (
                "test/foo/bar_test.rb",
                "require 'test_helper'\nclass BarTest < Minitest::Test\n  def test_calc\n    assert_equal 4, Foo::Bar.new.calc(2)\n  end\nend\n",
            ),
            (
                "test/lib/foo/bar_test.rb",
                "require 'test_helper'\nclass LibBarTest < Minitest::Test\n  def test_lib_calc\n    assert_equal 6, Foo::Bar.new.calc(3)\n  end\nend\n",
            ),
            (
                "test/models/extra_a_test.rb",
                "require 'test_helper'\nclass ExtraATest < ActiveSupport::TestCase\n  def test_a; end\nend\n",
            ),
            (
                "test/models/extra_b_test.rb",
                "require 'test_helper'\nclass ExtraBTest < ActiveSupport::TestCase\n  def test_b; end\nend\n",
            ),
        ]);

        // 1. Editing `app/models/user.rb` auto-detects `bin/rails test` and selects
        //    only `test/models/user_test.rb`.
        let user = dir.path().join("app/models/user.rb");
        let orig_user = fs::read_to_string(&user).unwrap();
        fs::write(&user, orig_user.replace("true", "false")).unwrap();

        let auto_p = plan_for(&workspace, None, false);
        assert_eq!(auto_p.runners[0].runner, Kind::Minitest);
        assert_eq!(auto_p.runners[0].mode, Mode::Subset);
        assert_eq!(
            auto_p.runners[0].steps[0].argv,
            ["bin/rails", "test", "test/models/user_test.rb"]
        );

        // `bundle exec rails test -v --seed 42` preserves display flags.
        let rails_flags = plan_for(
            &workspace,
            Some(&["bundle", "exec", "rails", "test", "-v", "--seed", "42"]),
            false,
        );
        assert_eq!(rails_flags.runners[0].mode, Mode::Subset);
        assert_eq!(
            rails_flags.runners[0].steps[0].argv,
            [
                "bundle",
                "exec",
                "rails",
                "test",
                "-v",
                "--seed",
                "42",
                "test/models/user_test.rb"
            ]
        );

        // `rake test` with 1 affected file uses `TEST=<file>` (never rewrites to `ruby`!).
        let rake_one = plan_for(&workspace, Some(&["bundle", "exec", "rake", "test"]), false);
        assert_eq!(rake_one.runners[0].runner, Kind::Minitest);
        assert_eq!(rake_one.runners[0].mode, Mode::Subset);
        assert_eq!(
            rake_one.runners[0].steps[0].argv,
            [
                "bundle",
                "exec",
                "rake",
                "test",
                "TEST=test/models/user_test.rb"
            ]
        );

        // Explicit scoping flags/dirs keep the command as given (never select outside `test/models`).
        for cmd in [
            &["rails", "test", "test/models"][..],
            &["rails", "test", "test/models/user_test.rb:4"][..],
            &["rails", "test", "-n", "test_active"][..],
            &["rails", "test", "--exclude", "slow"][..],
            &["rails", "test:models"][..],
            &["rails", "test:system"][..],
        ] {
            let p = plan_for(&workspace, Some(cmd), false);
            assert_eq!(
                p.runners[0].mode,
                Mode::Command,
                "{cmd:?} should stay Mode::Command"
            );
        }
        fs::write(&user, &orig_user).unwrap();

        // 2. Editing `app/controllers/orders_controller.rb` selects `test/controllers/orders_controller_test.rb`.
        let ctrl = dir.path().join("app/controllers/orders_controller.rb");
        let orig_ctrl = fs::read_to_string(&ctrl).unwrap();
        fs::write(&ctrl, orig_ctrl.replace("total(1)", "total(2)")).unwrap();
        let ctrl_p = plan_for(&workspace, Some(&["rails", "test"]), false);
        assert_eq!(ctrl_p.runners[0].mode, Mode::Subset);
        assert_eq!(
            ctrl_p.runners[0].steps[0].argv,
            [
                "rails",
                "test",
                "test/controllers/orders_controller_test.rb"
            ]
        );
        fs::write(&ctrl, &orig_ctrl).unwrap();

        // 3. Editing `lib/foo/bar.rb` selects BOTH `test/foo/bar_test.rb` and
        //    `test/lib/foo/bar_test.rb` under `rails test`, and falls back honestly
        //    under `rake test` (>1 file).
        let bar = dir.path().join("lib/foo/bar.rb");
        let orig_bar = fs::read_to_string(&bar).unwrap();
        fs::write(&bar, orig_bar.replace("n * 2", "n * 3")).unwrap();
        let rails_multi = plan_for(&workspace, Some(&["rails", "test"]), false);
        assert_eq!(rails_multi.runners[0].mode, Mode::Subset);
        assert_eq!(
            rails_multi.runners[0].steps[0].argv,
            [
                "rails",
                "test",
                "test/foo/bar_test.rb",
                "test/lib/foo/bar_test.rb"
            ]
        );
        let rake_multi = plan_for(&workspace, Some(&["rake", "test"]), false);
        assert_eq!(rake_multi.runners[0].mode, Mode::Full);
        assert!(
            rake_multi.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "runner-limit"),
            "{:?}",
            reason_lines(&rake_multi.runners[0])
        );
        fs::write(&bar, &orig_bar).unwrap();

        // 4. Directly editing a `test/**/*_test.rb` selects just that file.
        let ut = dir.path().join("test/models/user_test.rb");
        let orig_ut = fs::read_to_string(&ut).unwrap();
        fs::write(
            &ut,
            orig_ut.replace("assert User", "assert_equal true, User"),
        )
        .unwrap();
        let ut_p = plan_for(&workspace, Some(&["rails", "test"]), false);
        assert_eq!(ut_p.runners[0].mode, Mode::Subset);
        assert_eq!(
            ut_p.runners[0].steps[0].argv,
            ["rails", "test", "test/models/user_test.rb"]
        );
        fs::write(&ut, &orig_ut).unwrap();

        // 5. All helper/fixture/factory/config/schema/lockfile edits fall back cleanly.
        for rel in [
            "test/test_helper.rb",
            "test/application_system_test_case.rb",
            "test/support/auth.rb",
            "test/fixtures/orders.yml",
            "test/factories/orders.rb",
            "test/custom_util.rb",
            "Gemfile",
            "Gemfile.lock",
            "Rakefile",
            "config/routes.rb",
            "db/schema.rb",
            "db/structure.sql",
            ".ruby-version",
        ] {
            let path = dir.path().join(rel);
            let orig = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{orig}\n# touched\n")).unwrap();
            let p = plan_for(&workspace, Some(&["rails", "test"]), false);
            assert_eq!(
                p.runners[0].mode,
                Mode::Full,
                "{rel} edit must fall back to full suite: {:?}",
                reason_lines(&p.runners[0])
            );
            fs::write(&path, orig).unwrap();
        }
    }

    #[test]
    fn zig_selects_single_test_subset_and_falls_back_conservatively() {
        let billing_src = concat!(
            "const std = @import(\"std\");\n",
            "\n",
            "pub fn add(a: i32, b: i32) i32 {\n",
            "    return a + b;\n",
            "}\n",
            "\n",
            "pub fn sub(a: i32, b: i32) i32 {\n",
            "    return a - b;\n",
            "}\n",
            "\n",
            "pub fn shared(x: i32) i32 {\n",
            "    return x * 2;\n",
            "}\n",
            "\n",
            "test \"adds numbers\" {\n",
            "    try std.testing.expectEqual(@as(i32, 3), add(1, 2));\n",
            "    _ = shared(1);\n",
            "}\n",
            "\n",
            "test \"subtracts numbers\" {\n",
            "    try std.testing.expectEqual(@as(i32, 1), sub(3, 2));\n",
            "    _ = shared(2);\n",
            "}\n",
            "\n",
            "test sub {\n",
            "    try std.testing.expectEqual(@as(i32, 0), sub(2, 2));\n",
            "}\n",
        );
        let (dir, workspace) = git_repo(&[
            (
                "build.zig",
                "const std = @import(\"std\");\npub fn build(_: *std.Build) void {}\n",
            ),
            (
                "build.zig.zon",
                ".{ .name = \"demo\", .version = \"0.1.0\" }\n",
            ),
            ("src/billing.zig", billing_src),
            ("src/other.zig", "pub fn helper() i32 { return 1; }\n"),
            ("data.json", "{\"rate\": 5}\n"),
        ]);

        // 1. Editing `add` affects ONLY `test "adds numbers"` (1 of 3) -> `--test-filter`.
        let billing = dir.path().join("src/billing.zig");
        fs::write(
            &billing,
            billing_src.replace("return a + b;", "return a + b + 0;"),
        )
        .unwrap();

        let sub = plan_for(&workspace, Some(&["zig", "test", "src/billing.zig"]), false);
        assert_eq!(sub.runners[0].runner, Kind::ZigTest);
        assert_eq!(sub.runners[0].mode, Mode::Subset);
        assert_eq!(
            sub.runners[0].steps[0].argv,
            [
                "zig",
                "test",
                "src/billing.zig",
                "--test-filter",
                "adds numbers"
            ]
        );

        // 2. `zig build test` ALWAYS falls back honestly with a clear stated reason.
        let build_p = plan_for(&workspace, Some(&["zig", "build", "test"]), false);
        assert_eq!(build_p.runners[0].runner, Kind::ZigTest);
        assert_eq!(build_p.runners[0].mode, Mode::Full);
        assert!(
            build_p.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "runner-limit"),
            "{:?}",
            reason_lines(&build_p.runners[0])
        );

        // 3. Existing `--test-filter` keeps the command as given (`Mode::Command`).
        let prefiltered = plan_for(
            &workspace,
            Some(&["zig", "test", "--test-filter", "adds", "src/billing.zig"]),
            false,
        );
        assert_eq!(prefiltered.runners[0].mode, Mode::Command);

        // 4. Editing `shared` (reaches 2 tests) falls back honestly (cross-version
        //    single `--test-filter` soundness / too-broad).
        fs::write(
            &billing,
            billing_src.replace("return x * 2;", "return x * 3;"),
        )
        .unwrap();
        let multi = plan_for(&workspace, Some(&["zig", "test", "src/billing.zig"]), false);
        assert_eq!(multi.runners[0].mode, Mode::Full);
        assert!(
            multi.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "runner-limit"),
            "{:?}",
            reason_lines(&multi.runners[0])
        );

        // 5. Editing `test sub` directly subsets to `--test-filter sub`.
        fs::write(&billing, billing_src.replace("sub(2, 2)", "sub(3, 3)")).unwrap();
        let decl = plan_for(&workspace, Some(&["zig", "test", "src/billing.zig"]), false);
        assert_eq!(decl.runners[0].mode, Mode::Subset);
        assert_eq!(
            decl.runners[0].steps[0].argv,
            ["zig", "test", "src/billing.zig", "--test-filter", "sub"]
        );
        fs::write(&billing, billing_src).unwrap();

        // 6. `build.zig`, `build.zig.zon`, non-Zig files, and other `.zig` files fall back.
        for (rel, expected) in [
            ("build.zig", "workspace-config"),
            ("build.zig.zon", "workspace-config"),
            ("data.json", "non-zig-change"),
            ("src/other.zig", "multi-file"),
        ] {
            let path = dir.path().join(rel);
            let orig = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{orig}\n")).unwrap();
            let p = plan_for(&workspace, Some(&["zig", "test", "src/billing.zig"]), false);
            assert_eq!(p.runners[0].mode, Mode::Full, "{rel} must fall back");
            assert!(
                p.runners[0].reasons.iter().any(|r| r.code == expected),
                "{rel} expected {expected}, got {:?}",
                reason_lines(&p.runners[0])
            );
            fs::write(&path, orig).unwrap();
        }

        // 7. `refAllDecls`, external `@import("other.zig")`, and anonymous `test { ... }`
        //    blocks all force full-suite fallback.
        for (snippet, expected) in [
            (
                "test \"refs\" {\n    std.testing.refAllDecls(@This());\n}\n",
                "dynamic-import",
            ),
            ("const other = @import(\"other.zig\");\n", "dynamic-import"),
            (
                "test {\n    try std.testing.expect(true);\n}\n",
                "test-config",
            ),
        ] {
            let with_hazard = format!("{billing_src}\n{snippet}");
            fs::write(&billing, &with_hazard).unwrap();
            commit_all(dir.path(), "add zig hazard");
            fs::write(
                &billing,
                with_hazard.replace("return a + b;", "return a + b + 1;"),
            )
            .unwrap();
            let p = plan_for(&workspace, Some(&["zig", "test", "src/billing.zig"]), false);
            assert_eq!(p.runners[0].mode, Mode::Full, "{snippet} must fall back");
            assert!(
                p.runners[0].reasons.iter().any(|r| r.code == expected),
                "{snippet} expected {expected}, got {:?}",
                reason_lines(&p.runners[0])
            );
            fs::write(&billing, billing_src).unwrap();
            commit_all(dir.path(), "reset zig billing");
        }
    }

    #[test]
    fn bazel_transitive_multi_package_selection_scopes_and_soundness_fallbacks() {
        let lib_build = concat!(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_library\", \"cc_test\")\n",
            "package(default_visibility = [\"//visibility:public\"])\n",
            "# Comment with glob([\"*.cc\"]) and select({}) must not trigger fallback.\n",
            "cc_library(\n",
            "    name = \"math\",\n",
            "    srcs = [\"math.cc\"],\n",
            "    hdrs = [\"math.h\"],\n",
            ")\n",
            "cc_test(\n",
            "    name = \"math_test\",\n",
            "    srcs = [\"math_test.cc\"],\n",
            "    deps = [\":math\"],\n",
            ")\n",
            "cc_test(\n",
            "    name = \"manual_stress_test\",\n",
            "    srcs = [\"stress_test.cc\"],\n",
            "    deps = [\":math\"],\n",
            "    tags = [\"manual\"],\n",
            ")\n",
        );
        let app_build = concat!(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_library\", \"cc_test\")\n",
            "cc_library(\n",
            "    name = \"app\",\n",
            "    srcs = [\"app.cc\"],\n",
            "    deps = [\"//lib:math\"],\n",
            "    data = [\"//testdata:fixtures\"],\n",
            ")\n",
            "cc_test(\n",
            "    name = \"app_test\",\n",
            "    srcs = [\"app_test.cc\"],\n",
            "    deps = [\":app\"],\n",
            ")\n",
            "cc_test(\n",
            "    name = \"app_cli_test\",\n",
            "    srcs = [\"cli_test.cc\"],\n",
            ")\n",
        );
        let app_sub_build = concat!(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_test\")\n",
            "cc_test(\n",
            "    name = \"sub_test\",\n",
            "    srcs = [\"sub_test.cc\"],\n",
            "    deps = [\"//lib:math\"],\n",
            ")\n",
        );
        let docs_build = concat!(
            "sh_test(\n",
            "    name = \"lint_test\",\n",
            "    srcs = [\"lint_test.sh\"],\n",
            ")\n",
            "sh_test(\n",
            "    name = \"links_test\",\n",
            "    srcs = [\"links_test.sh\"],\n",
            ")\n",
            "sh_test(\n",
            "    name = \"spell_test\",\n",
            "    srcs = [\"spell_test.sh\"],\n",
            ")\n",
        );
        let testdata_build = concat!(
            "package(default_visibility = [\"//visibility:public\"])\n",
            "filegroup(\n",
            "    name = \"fixtures\",\n",
            "    srcs = [\"rates.json\"],\n",
            ")\n",
        );
        let tool_build = concat!(
            "cc_binary(\n",
            "    name = \"cli_bin\",\n",
            "    srcs = [\"cli_bin.cc\"],\n",
            ")\n",
        );

        let (dir, workspace) = git_repo(&[
            (
                "MODULE.bazel",
                "module(name = \"demo\", version = \"0.1.0\")\n",
            ),
            ("MODULE.bazel.lock", "{}\n"),
            ("WORKSPACE.bazel", "workspace(name = \"demo\")\n"),
            (".bazelrc", "test --test_output=errors\n"),
            (".bazelversion", "7.4.0\n"),
            ("README.md", "# Demo\n"),
            ("tools/helpers.bzl", "def helper(): pass\n"),
            ("lib/BUILD.bazel", lib_build),
            ("lib/math.h", "int add(int a, int b);\n"),
            ("lib/math.cc", "int add(int a, int b) { return a + b; }\n"),
            ("lib/math_test.cc", "int main() { return 0; }\n"),
            ("lib/stress_test.cc", "int main() { return 0; }\n"),
            ("app/BUILD.bazel", app_build),
            ("app/app.cc", "int run() { return 1; }\n"),
            ("app/app_test.cc", "int main() { return 0; }\n"),
            ("app/cli_test.cc", "int main() { return 0; }\n"),
            ("app/sub/BUILD.bazel", app_sub_build),
            ("app/sub/sub_test.cc", "int main() { return 0; }\n"),
            ("docs/BUILD.bazel", docs_build),
            ("docs/lint_test.sh", "#!/bin/sh\nexit 0\n"),
            ("docs/links_test.sh", "#!/bin/sh\nexit 0\n"),
            ("docs/spell_test.sh", "#!/bin/sh\nexit 0\n"),
            ("testdata/BUILD.bazel", testdata_build),
            ("testdata/rates.json", "{\"vat\": 20}\n"),
            ("tool/BUILD.bazel", tool_build),
            ("tool/cli_bin.cc", "int main() { return 0; }\n"),
        ]);

        // 1. Edit `lib/math.cc`: selects `//lib:math_test`, `//app:app_test`,
        //    `//app/sub:sub_test` (3 of 7 = 42%), skips `//docs:*`, `//app:app_cli_test`,
        //    AND strictly excludes `//lib:manual_stress_test` (`tags = ["manual"]`)!
        let math_cc = dir.path().join("lib/math.cc");
        let orig_math = fs::read_to_string(&math_cc).unwrap();
        fs::write(&math_cc, "int add(int a, int b) { return a + b + 1; }\n").unwrap();

        let full_scope = plan_for(
            &workspace,
            Some(&["bazel", "test", "--test_output=errors", "//..."]),
            false,
        );
        let r = &full_scope.runners[0];
        assert_eq!(r.runner, Kind::BazelTest);
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(r.indexed, 7);
        assert_eq!(r.selected, 3);
        assert_eq!(
            r.steps[0].argv,
            [
                "bazel",
                "test",
                "--test_output=errors",
                "//app/sub:sub_test",
                "//app:app_test",
                "//lib:math_test",
            ]
        );

        // Auto-detect (no explicit command) also picks BazelTest cleanly.
        let auto = plan_for(&workspace, None, false);
        assert_eq!(auto.runners.len(), 1);
        assert_eq!(auto.runners[0].runner, Kind::BazelTest);
        assert_eq!(auto.runners[0].mode, Mode::Subset);

        // 2. Scope `bazelisk test //app/...`: strictly excludes `//lib:math_test`!
        //    (2 of 3 = 66% -> add `--no-fallback` or check `//app:all` for 1 of 2 = 50%!)
        let app_all = plan_for(&workspace, Some(&["bazel", "test", "//app:all"]), false);
        assert_eq!(app_all.runners[0].mode, Mode::Subset);
        assert_eq!(app_all.runners[0].indexed, 2);
        assert_eq!(app_all.runners[0].selected, 1);
        assert_eq!(
            app_all.runners[0].steps[0].argv,
            ["bazel", "test", "//app:app_test"]
        );

        let app_rec_nf = plan_for(&workspace, Some(&["bazelisk", "test", "//app/..."]), true);
        assert_eq!(app_rec_nf.runners[0].mode, Mode::LowConfidence);
        assert_eq!(
            app_rec_nf.runners[0].steps[0].argv,
            ["bazelisk", "test", "//app/sub:sub_test", "//app:app_test"]
        );
        assert!(
            !app_rec_nf.runners[0].steps[0]
                .argv
                .iter()
                .any(|a| a.contains("//lib:")),
            "scope //app/... must never include //lib:math_test"
        );

        // 3. Scope `bazel test //docs/...` when `lib/math.cc` changed -> Mode::Nothing!
        let docs_only = plan_for(&workspace, Some(&["bazel", "test", "//docs/..."]), false);
        assert_eq!(docs_only.runners[0].mode, Mode::Nothing);
        assert!(docs_only.runners[0].steps.is_empty());

        // 4. Existing narrowing flags / concrete target / negative exclusion -> Mode::Command.
        for cmd in [
            &["bazel", "test", "//lib:math_test"][..],
            &["bazel", "test", "--test_filter=Add", "//..."][..],
            &["bazel", "test", "//...", "-//docs/..."][..],
        ] {
            let p = plan_for(&workspace, Some(cmd), false);
            assert_eq!(p.runners[0].mode, Mode::Command, "{cmd:?}");
        }

        // 5. Data filegroup dependency (`testdata/rates.json` -> `//testdata:fixtures` -> `//app:app` -> `//app:app_test`).
        fs::write(&math_cc, &orig_math).unwrap();
        let rates = dir.path().join("testdata/rates.json");
        let orig_rates = fs::read_to_string(&rates).unwrap();
        fs::write(&rates, "{\"vat\": 25}\n").unwrap();
        let data_plan = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(
            data_plan.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&data_plan.runners[0])
        );
        assert_eq!(
            data_plan.runners[0].steps[0].argv,
            ["bazel", "test", "//app:app_test"]
        );
        fs::write(&rates, &orig_rates).unwrap();

        // 6. Uncovered in-scope non-test target (`tool/cli_bin.cc`) must fall back (`no-tests`).
        let cli_bin = dir.path().join("tool/cli_bin.cc");
        let orig_cli = fs::read_to_string(&cli_bin).unwrap();
        fs::write(&cli_bin, "int main() { return 1; }\n").unwrap();
        let untested = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(untested.runners[0].mode, Mode::Full);
        assert!(
            untested.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "no-tests"),
            "{:?}",
            reason_lines(&untested.runners[0])
        );
        fs::write(&cli_bin, &orig_cli).unwrap();

        // 7. Unowned inert `README.md` does NOT force fallback -> Mode::Nothing.
        let readme = dir.path().join("README.md");
        let orig_readme = fs::read_to_string(&readme).unwrap();
        fs::write(&readme, "# Demo updated\n").unwrap();
        let doc_plan = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(doc_plan.runners[0].mode, Mode::Nothing);
        fs::write(&readme, &orig_readme).unwrap();

        // 8. ALL Bazel workspace/build/Starlark file edits force full-suite fallback.
        for (rel, expected_code) in [
            ("MODULE.bazel", "workspace-config"),
            ("MODULE.bazel.lock", "lockfile"),
            ("WORKSPACE.bazel", "workspace-config"),
            (".bazelrc", "workspace-config"),
            (".bazelversion", "workspace-config"),
            ("tools/helpers.bzl", "workspace-config"),
            ("lib/BUILD.bazel", "workspace-config"),
        ] {
            let path = dir.path().join(rel);
            let orig = fs::read_to_string(&path).unwrap();
            fs::write(&path, format!("{orig}\n")).unwrap();
            let p = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
            assert_eq!(p.runners[0].mode, Mode::Full, "{rel} must fall back");
            assert!(
                p.runners[0].reasons.iter().any(|r| r.code == expected_code),
                "{rel} expected {expected_code}, got {:?}",
                reason_lines(&p.runners[0])
            );
            fs::write(&path, orig).unwrap();
        }

        // 9. Unowned modified file (`lib/orphan.cc`) falls back (`bazel-unowned`).
        fs::write(
            dir.path().join("lib/orphan.cc"),
            "int orphan() { return 1; }\n",
        )
        .unwrap();
        let orphan_p = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(orphan_p.runners[0].mode, Mode::Full);
        assert!(
            orphan_p.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "bazel-unowned"),
            "{:?}",
            reason_lines(&orphan_p.runners[0])
        );
        fs::remove_file(dir.path().join("lib/orphan.cc")).unwrap();

        // 10. Dynamic BUILD constructs: `glob(...)` on modified dir, `select(...)`,
        //     `+` concatenation, unresolved variable, list comprehension, custom macro,
        //     and `test_suite(...)` ALL force conservative full-suite fallback.
        let lib_build_path = dir.path().join("lib/BUILD.bazel");
        let app_build_path = dir.path().join("app/BUILD.bazel");
        for (target_build, content, expected_code) in [
            (
                &lib_build_path,
                "cc_library(name = \"math\", srcs = glob([\"*.cc\"]), hdrs = [\"math.h\"])\n\
                 cc_test(name = \"math_test\", srcs = [\"math_test.cc\"], deps = [\":math\"])\n",
                "bazel-dynamic",
            ),
            (
                &app_build_path,
                "cc_library(name = \"app\", srcs = [\"app.cc\"], deps = select({\"//conditions:default\": [\"//lib:math\"]}))\n\
                 cc_test(name = \"app_test\", srcs = [\"app_test.cc\"], deps = [\":app\"])\n",
                "bazel-dynamic",
            ),
            (
                &app_build_path,
                "EXTRA = [\"//lib:math\"]\n\
                 cc_library(name = \"app\", srcs = [\"app.cc\"], deps = EXTRA)\n\
                 cc_test(name = \"app_test\", srcs = [\"app_test.cc\"], deps = [\":app\"])\n",
                "bazel-dynamic",
            ),
            (
                &app_build_path,
                "cc_library(name = \"app\", srcs = [\"app.cc\"] + [\"other.cc\"], deps = [\"//lib:math\"])\n\
                 cc_test(name = \"app_test\", srcs = [\"app_test.cc\"], deps = [\":app\"])\n",
                "bazel-dynamic",
            ),
            (
                &app_build_path,
                "cc_library(name = \"app\", srcs = [f for f in [\"app.cc\"]], deps = [\"//lib:math\"])\n\
                 cc_test(name = \"app_test\", srcs = [\"app_test.cc\"], deps = [\":app\"])\n",
                "bazel-dynamic",
            ),
            (
                &app_build_path,
                "load(\"//tools:helpers.bzl\", \"service_test\")\n\
                 service_test(name = \"app_test\", srcs = [\"app_test.cc\"])\n",
                "bazel-macro",
            ),
            (
                &app_build_path,
                "cc_library(name = \"app\", srcs = [\"app.cc\"], deps = [\"//lib:math\"])\n\
                 cc_test(name = \"app_test\", srcs = [\"app_test.cc\"], deps = [\":app\"])\n\
                 test_suite(name = \"all_app_tests\", tags = [\"fast\"])\n",
                "bazel-dynamic",
            ),
        ] {
            let orig_build = fs::read_to_string(target_build).unwrap();
            fs::write(target_build, content).unwrap();
            commit_all(dir.path(), "inject bazel hazard");
            fs::write(&math_cc, "int add(int a, int b) { return a + b + 9; }\n").unwrap();

            let p = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
            assert_eq!(p.runners[0].mode, Mode::Full, "{content} must fall back");
            assert!(
                p.runners[0].reasons.iter().any(|r| r.code == expected_code),
                "{content} expected {expected_code}, got {:?}",
                reason_lines(&p.runners[0])
            );

            fs::write(&math_cc, &orig_math).unwrap();
            fs::write(target_build, orig_build).unwrap();
            commit_all(dir.path(), "restore bazel build");
        }
    }

    #[test]
    fn bazel_shorthand_label_alias_genrule_and_rust_crate_resolution() {
        let (dir, workspace) = git_repo(&[
            ("MODULE.bazel", "module(name = \"poly\")\n"),
            (
                "core/BUILD.bazel",
                "cc_library(name = \"core\", srcs = [\"core.cc\"])\n\
                 cc_library(name = \"util\", srcs = [\"util.cc\"])\n\
                 genrule(name = \"gen\", srcs = [\"tmpl.in\"], outs = [\"gen.cc\"], cmd = \"cp $< $@\")\n\
                 cc_library(name = \"generated\", srcs = [\":gen.cc\"])\n\
                 alias(name = \"core_alias\", actual = \":core\")\n\
                 alias(name = \"util_alias\", actual = \":util\")\n",
            ),
            ("core/core.cc", "int c() { return 1; }\n"),
            ("core/util.cc", "int u() { return 1; }\n"),
            ("core/tmpl.in", "int g() { return 2; }\n"),
            (
                "svc/BUILD.bazel",
                "load(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_test\")\n\
                 cc_test(name = \"svc_test\", srcs = [\"svc_test.cc\"], deps = [\"//core\"])\n\
                 cc_test(name = \"util_test\", srcs = [\"util_test.cc\"], deps = [\"//core:util_alias\"])\n\
                 cc_test(name = \"gen_test\", srcs = [\"gen_test.cc\"], deps = [\"//core:generated\"])\n\
                 rust_library(name = \"calc\", srcs = [\"calc.rs\"])\n\
                 rust_test(name = \"calc_test\", crate = \":calc\")\n\
                 sh_test(name = \"other_test\", srcs = [\"other.sh\"])\n",
            ),
            ("svc/svc_test.cc", "int main() { return 0; }\n"),
            ("svc/util_test.cc", "int main() { return 0; }\n"),
            ("svc/gen_test.cc", "int main() { return 0; }\n"),
            ("svc/calc.rs", "pub fn f() -> i32 { 1 }\n"),
            ("svc/other.sh", "#!/bin/sh\nexit 0\n"),
        ]);

        // Shorthand `//core` resolves to `//core:core` (and unused `core_alias` to covered target does not false-fallback).
        let core_cc = dir.path().join("core/core.cc");
        let orig_core = fs::read_to_string(&core_cc).unwrap();
        fs::write(&core_cc, "int c() { return 2; }\n").unwrap();
        let p1 = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(
            p1.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p1.runners[0])
        );
        assert_eq!(
            p1.runners[0].steps[0].argv,
            ["bazel", "test", "//svc:svc_test"]
        );
        fs::write(&core_cc, orig_core).unwrap();

        // Reverse deps traverse through `alias(name = "util_alias", actual = ":util")`.
        let util_cc = dir.path().join("core/util.cc");
        let orig_util = fs::read_to_string(&util_cc).unwrap();
        fs::write(&util_cc, "int u() { return 2; }\n").unwrap();
        let p_alias = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(
            p_alias.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_alias.runners[0])
        );
        assert_eq!(
            p_alias.runners[0].steps[0].argv,
            ["bazel", "test", "//svc:util_test"]
        );
        fs::write(&util_cc, orig_util).unwrap();

        // `genrule` output chain: `core/tmpl.in` -> `//core:gen` -> `:gen.cc` -> `//core:generated` -> `//svc:gen_test`.
        let tmpl = dir.path().join("core/tmpl.in");
        let orig_tmpl = fs::read_to_string(&tmpl).unwrap();
        fs::write(&tmpl, "int g() { return 3; }\n").unwrap();
        let p2 = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(
            p2.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p2.runners[0])
        );
        assert_eq!(
            p2.runners[0].steps[0].argv,
            ["bazel", "test", "//svc:gen_test"]
        );
        fs::write(&tmpl, orig_tmpl).unwrap();

        // `rust_test(crate = ":calc")` traces `svc/calc.rs` -> `//svc:calc` -> `//svc:calc_test`.
        let calc = dir.path().join("svc/calc.rs");
        fs::write(&calc, "pub fn f() -> i32 { 2 }\n").unwrap();
        let p3 = plan_for(&workspace, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(
            p3.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p3.runners[0])
        );
        assert_eq!(
            p3.runners[0].steps[0].argv,
            ["bazel", "test", "//svc:calc_test"]
        );
    }

    #[test]
    fn rust_trait_and_trait_impl_edits_select_dyn_generic_supertrait_and_concrete_tests() {
        let worker_src = concat!(
            "use crate::scanner::{Base, Scanner, UnusedTrait};\n",
            "pub struct Worker;\n",
            "impl Worker {\n",
            "    fn scan_detail(&self) -> u32 { 42 }\n",
            "    fn base_detail(&self) -> u32 { 7 }\n",
            "}\n",
            "impl Base for Worker {\n",
            "    fn base_op(&self) -> u32 { self.base_detail() }\n",
            "}\n",
            "impl Scanner for Worker {\n",
            "    fn scan(&self) -> u32 { self.scan_detail() }\n",
            "}\n",
            "impl UnusedTrait for Worker {\n",
            "    fn unused_op(&self) -> u32 { 99 }\n",
            "}\n",
        );
        let scanner_src = concat!(
            "pub trait Base {\n",
            "    fn base_op(&self) -> u32;\n",
            "}\n",
            "pub trait Scanner: Base {\n",
            "    fn scan(&self) -> u32;\n",
            "    fn describe(&self) -> u32 {\n",
            "        self.scan() + self.base_op()\n",
            "    }\n",
            "}\n",
            "pub trait UnusedTrait {\n",
            "    fn unused_op(&self) -> u32;\n",
            "}\n",
        );
        let (dir, workspace) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"trait_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod scanner;\npub mod worker;\npub mod other;\npub mod runner;\npub mod direct;\npub mod unrelated;\n",
            ),
            ("src/scanner.rs", scanner_src),
            ("src/worker.rs", worker_src),
            (
                "src/other.rs",
                concat!(
                    "use crate::scanner::{Base, Scanner};\n",
                    "pub struct OtherWorker;\n",
                    "impl Base for OtherWorker {\n",
                    "    fn base_op(&self) -> u32 { 3 }\n",
                    "}\n",
                    "impl Scanner for OtherWorker {\n",
                    "    fn scan(&self) -> u32 { 11 }\n",
                    "}\n",
                ),
            ),
            (
                "src/runner.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "pub fn via_dyn(s: &dyn Scanner) -> u32 { s.scan() + s.base_op() }\n",
                    "pub fn via_generic<T: Scanner>(s: &T) -> u32 { s.scan() }\n",
                    "pub fn via_default(w: &crate::worker::Worker) -> u32 { w.describe() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    use crate::worker::Worker;\n",
                    "    #[test] fn test_dyn() { assert_eq!(via_dyn(&Worker), 49); }\n",
                    "    #[test] fn test_generic() { assert_eq!(via_generic(&Worker), 42); }\n",
                    "    #[test] fn test_default() { assert_eq!(via_default(&Worker), 49); }\n",
                    "}\n",
                ),
            ),
            (
                "src/direct.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "use crate::worker::Worker;\n",
                    "use crate::other::OtherWorker;\n",
                    "pub fn direct_worker(w: &Worker) -> u32 { w.scan() }\n",
                    "pub fn direct_other(o: &OtherWorker) -> u32 { o.scan() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn test_direct_worker() { assert_eq!(direct_worker(&Worker), 42); }\n",
                    "    #[test] fn test_direct_other() { assert_eq!(direct_other(&OtherWorker), 11); }\n",
                    "}\n",
                ),
            ),
            (
                "src/unrelated.rs",
                concat!(
                    "pub fn nope(x: u32) -> u32 { x + 1 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn u1() { assert_eq!(nope(1), 2); }\n",
                    "    #[test] fn u2() { assert_eq!(nope(2), 3); }\n",
                    "    #[test] fn u3() { assert_eq!(nope(3), 4); }\n",
                    "    #[test] fn u4() { assert_eq!(nope(4), 5); }\n",
                    "    #[test] fn u5() { assert_eq!(nope(5), 6); }\n",
                    "    #[test] fn u6() { assert_eq!(nope(6), 7); }\n",
                    "    #[test] fn u7() { assert_eq!(nope(7), 8); }\n",
                    "    #[test] fn u8() { assert_eq!(nope(8), 9); }\n",
                    "}\n",
                ),
            ),
        ]);

        let worker_path = dir.path().join("src/worker.rs");
        let scanner_path = dir.path().join("src/scanner.rs");

        // 1. Editing a private helper called ONLY by `impl Scanner for Worker`
        //    selects `&dyn Scanner`, `<T: Scanner>`, default method, and direct
        //    concrete tests cleanly WITHOUT `inferred-only` fallback or unrelated tests.
        fs::write(&worker_path, worker_src.replace("42", "43")).unwrap();
        let p_impl = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r = &p_impl.runners[0];
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        let selected_ids: Vec<&str> = r.tests.iter().map(|t| t.id.as_str()).collect();
        for expected in [
            "runner::tests::test_dyn",
            "runner::tests::test_generic",
            "runner::tests::test_default",
            "direct::tests::test_direct_worker",
        ] {
            assert!(
                selected_ids.contains(&expected),
                "impl Scanner edit missed {expected}: {selected_ids:?}"
            );
        }
        assert!(
            !selected_ids.iter().any(|id| id.contains("unrelated")),
            "unrelated tests must not be selected: {selected_ids:?}"
        );
        assert!(
            r.tests
                .iter()
                .any(|t| t.id == "runner::tests::test_dyn" && t.why.contains("trait dispatch")),
            "expected trait dispatch evidence in why: {:?}",
            r.tests.iter().map(|t| (&t.id, &t.why)).collect::<Vec<_>>()
        );

        // Nextest also selects the same bounded subset cleanly.
        let p_nx = plan_for(
            &workspace,
            Some(&["cargo", "nextest", "run", "--offline"]),
            false,
        );
        assert_eq!(
            p_nx.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_nx.runners[0])
        );
        assert!(
            p_nx.runners[0].steps[0]
                .argv
                .contains(&"runner::tests::test_dyn".to_owned())
        );

        // 2. Editing a supertrait impl helper (`impl Base for Worker`) selects
        //    `&dyn Scanner` supertrait callers cleanly as a subset.
        fs::write(&worker_path, worker_src.replace(" 7 ", " 8 ")).unwrap();
        let p_super = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r_super = &p_super.runners[0];
        assert_eq!(r_super.mode, Mode::Subset, "{:?}", reason_lines(r_super));
        let super_ids: Vec<&str> = r_super.tests.iter().map(|t| t.id.as_str()).collect();
        assert!(
            super_ids.contains(&"runner::tests::test_dyn"),
            "supertrait edit missed test_dyn: {super_ids:?}"
        );
        assert!(
            super_ids.contains(&"runner::tests::test_default"),
            "supertrait edit missed test_default: {super_ids:?}"
        );

        // 3. Editing an untested trait impl (`impl UnusedTrait for Worker`) MUST fall back.
        fs::write(&worker_path, worker_src.replace("99", "100")).unwrap();
        let p_unused = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(p_unused.runners[0].mode, Mode::Full);
        assert!(
            p_unused.runners[0]
                .reasons
                .iter()
                .any(|reason| reason.code == "no-tests"),
            "{:?}",
            reason_lines(&p_unused.runners[0])
        );
        fs::write(&worker_path, worker_src).unwrap();

        // 4. Editing a trait method (`Scanner::scan` or `Scanner::describe`) selects
        //    BOTH trait callers (`&dyn Scanner`, `<T: Scanner>`) AND concrete impl tests!
        fs::write(
            &scanner_path,
            scanner_src.replace(
                "fn scan(&self) -> u32;",
                "fn scan(&self) -> u32; // changed",
            ),
        )
        .unwrap();
        let p_trait = plan_for(&workspace, Some(&["cargo", "test", "--offline"]), false);
        let r_trait = &p_trait.runners[0];
        assert_eq!(r_trait.mode, Mode::Subset, "{:?}", reason_lines(r_trait));
        let trait_ids: Vec<&str> = r_trait.tests.iter().map(|t| t.id.as_str()).collect();
        for expected in [
            "runner::tests::test_dyn",
            "runner::tests::test_generic",
            "runner::tests::test_default",
            "direct::tests::test_direct_worker",
            "direct::tests::test_direct_other",
        ] {
            assert!(
                trait_ids.contains(&expected),
                "trait method edit missed {expected}: {trait_ids:?}"
            );
        }
        assert!(
            !trait_ids.iter().any(|id| id.contains("unrelated")),
            "unrelated tests must not be selected: {trait_ids:?}"
        );
    }

    #[test]
    fn schema_edits_select_bounded_openapi_asyncapi_graphql_proto_and_sql_subsets() {
        // A. OpenAPI (`spec/common.yaml` + `spec/openapi.yaml`) -> Python FastAPI & Vitest TS.
        if Grammar::Python.is_available() && Grammar::TypeScript.is_available() {
            let common_yaml = concat!(
                "openapi: 3.0.3\n",
                "components:\n",
                "  schemas:\n",
                "    Money:\n",
                "      type: object\n",
                "      properties:\n",
                "        amount:\n",
                "          type: integer\n",
            );
            let openapi_yaml = concat!(
                "openapi: 3.0.3\n",
                "servers:\n",
                "  - url: /api/v1\n",
                "paths:\n",
                "  /orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          content:\n",
                "            application/json:\n",
                "              schema:\n",
                "                $ref: '#/components/schemas/Order'\n",
                "components:\n",
                "  schemas:\n",
                "    Order:\n",
                "      type: object\n",
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
            );
            let (dir, workspace) = git_repo(&[
                ("spec/common.yaml", common_yaml),
                ("spec/openapi.yaml", openapi_yaml),
                ("backend/pytest.ini", "[pytest]\n"),
                (
                    "backend/orders.py",
                    concat!(
                        "from fastapi import APIRouter\n",
                        "router = APIRouter(prefix=\"/api/v1\")\n\n",
                        "@router.get(\"/orders/{order_id}\")\n",
                        "def get_order_handler(order_id: str):\n",
                        "    return {\"id\": order_id}\n",
                    ),
                ),
                (
                    "backend/test_orders.py",
                    concat!(
                        "from backend.orders import get_order_handler\n\n",
                        "def test_get_order_handler():\n",
                        "    assert get_order_handler(\"1\")\n",
                    ),
                ),
                (
                    "backend/test_unrelated.py",
                    concat!(
                        "def test_unrelated_one():\n    assert 1 == 1\n\n",
                        "def test_unrelated_two():\n    assert 2 == 2\n\n",
                        "def test_unrelated_three():\n    assert 3 == 3\n",
                    ),
                ),
                (
                    "web/package.json",
                    r#"{"devDependencies":{"vitest":"^1.0.0"}}"#,
                ),
                (
                    "web/orders.ts",
                    "export async function fetchOrder(id: string) { return fetch(`/api/v1/orders/${id}`); }\n",
                ),
                (
                    "web/orders.test.ts",
                    "import { fetchOrder } from './orders';\nit('fetches order', () => fetchOrder('1'));\n",
                ),
                ("web/u1.test.ts", "it('u1', () => {});\n"),
                ("web/u2.test.ts", "it('u2', () => {});\n"),
                ("web/u3.test.ts", "it('u3', () => {});\n"),
            ]);

            // Editing `Money` in `spec/common.yaml` selects bounded subsets for BOTH pytest & vitest!
            fs::write(
                dir.path().join("spec/common.yaml"),
                common_yaml.replace("type: integer", "type: number"),
            )
            .unwrap();
            let p_py = plan_for(&workspace, Some(&["pytest"]), false);
            assert_eq!(
                p_py.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_py.runners[0])
            );
            assert!(
                p_py.runners[0].steps[0]
                    .argv
                    .iter()
                    .any(|arg| arg.starts_with("backend/test_orders.py")),
                "{:?}",
                p_py.runners[0].steps[0].argv
            );
            assert!(
                !p_py.runners[0].steps[0]
                    .argv
                    .iter()
                    .any(|arg| arg.contains("test_unrelated")),
                "{:?}",
                p_py.runners[0].steps[0].argv
            );

            let p_ts = plan_for(&workspace, Some(&["vitest", "run"]), false);
            assert_eq!(
                p_ts.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_ts.runners[0])
            );
            assert_eq!(
                p_ts.runners[0].steps[0].argv,
                ["vitest", "run", "web/orders.test.ts"]
            );
        }

        // B. AsyncAPI (`spec/asyncapi.yaml`) -> Rust handler & Cargo subset (no build.rs).
        let asyncapi_yaml = concat!(
            "asyncapi: 3.0.0\n",
            "info:\n",
            "  title: Billing Events\n",
            "  version: 1.0.0\n",
            "channels:\n",
            "  ordersCreated:\n",
            "    address: orders.created\n",
            "    messages:\n",
            "      OrderCreated:\n",
            "        $ref: '#/components/messages/OrderCreated'\n",
            "components:\n",
            "  messages:\n",
            "    OrderCreated:\n",
            "      payload:\n",
            "        $ref: '#/components/schemas/OrderCreatedPayload'\n",
            "  schemas:\n",
            "    OrderCreatedPayload:\n",
            "      type: object\n",
            "      properties:\n",
            "        order_id:\n",
            "          type: string\n",
        );
        let (dir_async, ws_async) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"evt_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("spec/asyncapi.yaml", asyncapi_yaml),
            (
                "src/lib.rs",
                concat!(
                    "pub struct OrderCreatedPayload { pub order_id: String }\n",
                    "pub fn handle_event(p: OrderCreatedPayload) -> usize { p.order_id.len() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn test_event() { assert_eq!(handle_event(OrderCreatedPayload { order_id: \"1\".into() }), 1); }\n",
                    "    #[test] fn u1() { assert_eq!(1, 1); }\n",
                    "    #[test] fn u2() { assert_eq!(2, 2); }\n",
                    "    #[test] fn u3() { assert_eq!(3, 3); }\n",
                    "}\n",
                ),
            ),
        ]);
        fs::write(
            dir_async.path().join("spec/asyncapi.yaml"),
            asyncapi_yaml.replace("type: string", "type: integer"),
        )
        .unwrap();
        let p_async = plan_for(&ws_async, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(
            p_async.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_async.runners[0])
        );
        assert!(
            p_async.runners[0].steps[0]
                .argv
                .contains(&"tests::test_event".to_owned()),
            "{:?}",
            p_async.runners[0].steps[0].argv
        );

        // C. GraphQL (`schema/base.graphql` + `schema/ops.gql`) & Prisma
        //    (`prisma/customer.prisma` + `prisma/orders.prisma`) -> Vitest subsets.
        if Grammar::TypeScript.is_available() {
            let base_gql = "type BillingCurrency {\n  code: String!\n}\n";
            let cust_prisma = "model AccountHolder {\n  id Int @id\n}\n";
            let (dir_gql, ws_gql) = git_repo(&[
                ("schema/base.graphql", base_gql),
                (
                    "schema/ops.gql",
                    concat!(
                        "type BillingInvoice { id: ID!, currency: BillingCurrency! }\n",
                        "type Query { billingInvoice(id: ID!): BillingInvoice }\n",
                    ),
                ),
                ("prisma/customer.prisma", cust_prisma),
                (
                    "prisma/orders.prisma",
                    concat!(
                        "model PurchaseLedger {\n",
                        "  id       Int           @id\n",
                        "  holderId Int\n",
                        "  holder   AccountHolder @relation(fields: [holderId], references: [id])\n",
                        "}\n",
                    ),
                ),
                ("package.json", r#"{"devDependencies":{"vitest":"^1.0.0"}}"#),
                (
                    "web/handlers.ts",
                    concat!(
                        "import { PrismaClient } from '@prisma/client';\n",
                        "export function resolveInvoice(resolver: QueryResolver, id: string) {\n",
                        "  return resolver.billingInvoice(id);\n",
                        "}\n",
                        "export function findLedger(prisma: PrismaClient, id: number) {\n",
                        "  return prisma.purchaseLedger.findUnique({ where: { id } });\n",
                        "}\n",
                    ),
                ),
                (
                    "web/handlers.test.ts",
                    concat!(
                        "import { resolveInvoice, findLedger } from './handlers';\n",
                        "it('resolves', () => { resolveInvoice({} as any, '1'); });\n",
                        "it('finds ledger', () => { findLedger({} as any, 1); });\n",
                    ),
                ),
                ("web/u1.test.ts", "it('u1', () => {});\n"),
                ("web/u2.test.ts", "it('u2', () => {});\n"),
                ("web/u3.test.ts", "it('u3', () => {});\n"),
            ]);
            fs::write(
                dir_gql.path().join("schema/base.graphql"),
                base_gql.replace("String!", "ID!"),
            )
            .unwrap();
            let p_gql = plan_for(&ws_gql, Some(&["vitest", "run"]), false);
            assert_eq!(
                p_gql.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_gql.runners[0])
            );
            assert_eq!(
                p_gql.runners[0].steps[0].argv,
                ["vitest", "run", "web/handlers.test.ts"]
            );
            fs::write(dir_gql.path().join("schema/base.graphql"), base_gql).unwrap();

            fs::write(
                dir_gql.path().join("prisma/customer.prisma"),
                cust_prisma.replace("id Int @id", "id BigInt @id"),
            )
            .unwrap();
            let p_prisma = plan_for(&ws_gql, Some(&["vitest", "run"]), false);
            assert_eq!(
                p_prisma.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_prisma.runners[0])
            );
            assert_eq!(
                p_prisma.runners[0].steps[0].argv,
                ["vitest", "run", "web/handlers.test.ts"]
            );
        }

        // D. Non-migration SQL (`db/schema.sql`, NOT read at runtime) -> Python pytest subset.
        if Grammar::Sql.is_available() && Grammar::Python.is_available() {
            let schema_sql = concat!(
                "CREATE TABLE purchase_orders (\n",
                "  order_id INTEGER PRIMARY KEY,\n",
                "  total_cents INTEGER NOT NULL\n",
                ");\n",
            );
            let (dir_sql, ws_sql) = git_repo(&[
                ("db/schema.sql", schema_sql),
                (
                    "backend/repo.py",
                    "def query_orders(db):\n    return db.execute('SELECT order_id FROM purchase_orders')\n",
                ),
                (
                    "backend/test_orders.py",
                    concat!(
                        "from backend.repo import query_orders\n",
                        "def test_query_orders():\n    assert query_orders(None) is not None\n",
                    ),
                ),
                (
                    "backend/test_unrelated.py",
                    concat!(
                        "def test_u1():\n    assert 1 == 1\n",
                        "def test_u2():\n    assert 2 == 2\n",
                        "def test_u3():\n    assert 3 == 3\n",
                    ),
                ),
            ]);
            fs::write(
                dir_sql.path().join("db/schema.sql"),
                schema_sql.replace("INTEGER NOT NULL", "BIGINT NOT NULL"),
            )
            .unwrap();
            let p_sql = plan_for(&ws_sql, Some(&["pytest"]), false);
            assert_eq!(
                p_sql.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_sql.runners[0])
            );
            assert!(
                p_sql.runners[0].steps[0]
                    .argv
                    .iter()
                    .any(|arg| arg.starts_with("backend/test_orders.py")),
                "{:?}",
                p_sql.runners[0].steps[0].argv
            );
            assert!(
                !p_sql.runners[0].steps[0]
                    .argv
                    .iter()
                    .any(|arg| arg.contains("test_unrelated")),
                "{:?}",
                p_sql.runners[0].steps[0].argv
            );
        }

        // E. Protobuf (`proto/common.proto` + `proto/orders.proto`) -> Cargo WITHOUT `build.rs`.
        let common_proto = "syntax = \"proto3\";\nmessage Money {\n  int64 nanos = 1;\n}\n";
        let (dir_proto, ws_proto) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"proto_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("proto/common.proto", common_proto),
            (
                "proto/orders.proto",
                concat!(
                    "syntax = \"proto3\";\n",
                    "import \"proto/common.proto\";\n",
                    "message CreateOrderRequest { Money total = 1; }\n",
                    "message ProtoOrder { string id = 1; Money total = 2; }\n",
                    "service OrderService {\n",
                    "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                    "}\n",
                ),
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn submit_order(req: pb::CreateOrderRequest) -> pb::ProtoOrder {\n",
                    "    pb::OrderServiceClient::CreateOrder(req)\n",
                    "}\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn test_submit_order() { let _ = submit_order(todo!()); }\n",
                    "    #[test] fn u1() { assert_eq!(1, 1); }\n",
                    "    #[test] fn u2() { assert_eq!(2, 2); }\n",
                    "    #[test] fn u3() { assert_eq!(3, 3); }\n",
                    "}\n",
                ),
            ),
        ]);
        fs::write(
            dir_proto.path().join("proto/common.proto"),
            common_proto.replace("int64 nanos = 1;", "int64 units = 1;"),
        )
        .unwrap();
        let p_proto = plan_for(&ws_proto, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(
            p_proto.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_proto.runners[0])
        );
        assert!(
            p_proto.runners[0].steps[0]
                .argv
                .contains(&"tests::test_submit_order".to_owned()),
            "{:?}",
            p_proto.runners[0].steps[0].argv
        );
    }

    #[test]
    fn schema_edits_fall_back_conservatively_on_migrations_codegen_build_rs_runtime_reads_and_unbounded_hunks()
     {
        // 1. Cargo workspace WITH `build.rs`: editing `.proto` MUST fall back with `schema-codegen`.
        let common_proto = "syntax = \"proto3\";\nmessage Money {\n  int64 nanos = 1;\n}\n";
        let (dir_brs, ws_brs) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"proto_brs\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "build.rs",
                "fn main() { println!(\"cargo:rerun-if-changed=proto\"); }\n",
            ),
            ("proto/common.proto", common_proto),
            (
                "proto/orders.proto",
                "syntax = \"proto3\";\nimport \"proto/common.proto\";\nservice OrderService { rpc CreateOrder(Money) returns (Money); }\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn submit_order(req: pb::Money) -> pb::Money { pb::OrderServiceClient::CreateOrder(req) }\n",
                    "#[cfg(test)] mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn test_submit_order() { let _ = submit_order(todo!()); }\n",
                    "    #[test] fn u1() {}\n    #[test] fn u2() {}\n    #[test] fn u3() {}\n",
                    "}\n",
                ),
            ),
        ]);
        fs::write(
            dir_brs.path().join("proto/common.proto"),
            common_proto.replace("int64 nanos = 1;", "int64 units = 1;"),
        )
        .unwrap();
        let p_brs = plan_for(&ws_brs, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(p_brs.runners[0].mode, Mode::Full);
        assert!(
            p_brs.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "schema-codegen" && r.message.contains("build.rs")),
            "{:?}",
            reason_lines(&p_brs.runners[0])
        );

        // 2. `buf.gen.yaml` present or edited: editing `.proto` or `buf.gen.yaml` MUST fall back.
        let (dir_buf, ws_buf) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"proto_buf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("buf.gen.yaml", "version: v1\nplugins: []\n"),
            ("proto/common.proto", common_proto),
            (
                "src/lib.rs",
                concat!(
                    "pub fn use_money(m: pb::Money) -> pb::Money { m }\n",
                    "#[cfg(test)] mod tests {\n",
                    "    use super::*;\n",
                    "    #[test] fn test_money() { let _ = use_money(todo!()); }\n",
                    "    #[test] fn u1() {}\n    #[test] fn u2() {}\n    #[test] fn u3() {}\n",
                    "}\n",
                ),
            ),
        ]);
        fs::write(
            dir_buf.path().join("proto/common.proto"),
            common_proto.replace("nanos", "units"),
        )
        .unwrap();
        let p_buf = plan_for(&ws_buf, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(p_buf.runners[0].mode, Mode::Full);
        assert!(
            p_buf.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "schema-codegen" && r.message.contains("buf.gen.yaml")),
            "{:?}",
            reason_lines(&p_buf.runners[0])
        );
        fs::write(dir_buf.path().join("proto/common.proto"), common_proto).unwrap();
        fs::write(
            dir_buf.path().join("buf.gen.yaml"),
            "version: v2\nplugins: []\n",
        )
        .unwrap();
        let p_buf_cfg = plan_for(&ws_buf, Some(&["cargo", "test", "--offline"]), false);
        assert_eq!(p_buf_cfg.runners[0].mode, Mode::Full);
        assert!(
            p_buf_cfg.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "schema-codegen"),
            "{:?}",
            reason_lines(&p_buf_cfg.runners[0])
        );

        // 3. Migrations (`migrations/**`, `prisma/migrations/**`, `db/structure.sql`) & global
        //    runtime schema test fixture (`open("db/schema.sql")`) MUST ALWAYS fall back!
        if Grammar::Sql.is_available() && Grammar::Python.is_available() {
            let schema_sql = "CREATE TABLE purchase_orders (\n  order_id INTEGER PRIMARY KEY\n);\n";
            let mig_sql = "ALTER TABLE purchase_orders ADD COLUMN note TEXT;\n";
            let prisma_mig = "CREATE TABLE purchase_orders (order_id INTEGER PRIMARY KEY);\n";
            let (dir_mig, ws_mig) = git_repo(&[
                ("db/schema.sql", schema_sql),
                ("db/structure.sql", schema_sql),
                ("migrations/001_orders.sql", mig_sql),
                ("prisma/migrations/20260101_init/migration.sql", prisma_mig),
                (
                    "backend/db_helper.py",
                    "from pathlib import Path\ndef load_schema():\n    return Path('db/schema.sql').read_text()\n",
                ),
                (
                    "backend/repo.py",
                    "def query_orders(db):\n    return db.execute('SELECT order_id FROM purchase_orders')\n",
                ),
                (
                    "backend/test_orders.py",
                    concat!(
                        "from backend.repo import query_orders\n",
                        "def test_query_orders():\n    assert query_orders(None) is not None\n",
                        "def test_u1():\n    assert 1 == 1\n",
                        "def test_u2():\n    assert 2 == 2\n",
                        "def test_u3():\n    assert 3 == 3\n",
                    ),
                ),
            ]);

            // 3a. Runtime schema read in `backend/db_helper.py` forces fallback on `db/schema.sql`.
            fs::write(
                dir_mig.path().join("db/schema.sql"),
                schema_sql.replace("INTEGER PRIMARY KEY", "BIGINT PRIMARY KEY"),
            )
            .unwrap();
            let p_rt = plan_for(&ws_mig, Some(&["pytest"]), false);
            assert_eq!(p_rt.runners[0].mode, Mode::Full);
            assert!(
                p_rt.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-runtime-load" && r.message.contains("db_helper.py")),
                "{:?}",
                reason_lines(&p_rt.runners[0])
            );
            fs::write(dir_mig.path().join("db/schema.sql"), schema_sql).unwrap();

            // 3b. `migrations/001_orders.sql` & `prisma/migrations/...` fall back with `schema-migration`.
            for (rel, orig, replacement) in [
                (
                    "migrations/001_orders.sql",
                    mig_sql,
                    "ALTER TABLE purchase_orders ADD COLUMN memo TEXT;\n",
                ),
                (
                    "prisma/migrations/20260101_init/migration.sql",
                    prisma_mig,
                    "CREATE TABLE purchase_orders (order_id BIGINT PRIMARY KEY);\n",
                ),
            ] {
                fs::write(dir_mig.path().join(rel), replacement).unwrap();
                let p_m = plan_for(&ws_mig, Some(&["pytest"]), false);
                assert_eq!(p_m.runners[0].mode, Mode::Full, "{rel}");
                assert!(
                    p_m.runners[0]
                        .reasons
                        .iter()
                        .any(|r| r.code == "schema-migration"),
                    "{rel}: {:?}",
                    reason_lines(&p_m.runners[0])
                );
                fs::write(dir_mig.path().join(rel), orig).unwrap();
            }

            // 3c. `db/structure.sql` falls back for pytest too (not only Minitest).
            fs::write(
                dir_mig.path().join("db/structure.sql"),
                schema_sql.replace("INTEGER", "BIGINT"),
            )
            .unwrap();
            let p_struct = plan_for(&ws_mig, Some(&["pytest"]), false);
            assert_eq!(p_struct.runners[0].mode, Mode::Full);
            fs::write(dir_mig.path().join("db/structure.sql"), schema_sql).unwrap();
        }

        // 4. OpenAPI soundness guards: unindexed top-level edit, 0-link symbol,
        //    deleted symbol, mixed linked+unlinked edit, and deleted schema file.
        if Grammar::Python.is_available() {
            let openapi_yaml = concat!(
                "openapi: 3.0.3\n",
                "servers:\n",
                "  - url: /api/v1\n",
                "paths:\n",
                "  /orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          content:\n",
                "            application/json:\n",
                "              schema:\n",
                "                $ref: '#/components/schemas/Order'\n",
                "components:\n",
                "  schemas:\n",
                "    Order:\n",
                "      type: object\n",
                "      properties:\n",
                "        id:\n",
                "          type: string\n",
                "    OrphanModel:\n",
                "      type: object\n",
                "      properties:\n",
                "        flag:\n",
                "          type: boolean\n",
            );
            let (dir_oa, ws_oa) = git_repo(&[
                ("spec/openapi.yaml", openapi_yaml),
                (
                    "backend/orders.py",
                    concat!(
                        "from fastapi import APIRouter\n",
                        "router = APIRouter(prefix=\"/api/v1\")\n\n",
                        "@router.get(\"/orders/{order_id}\")\n",
                        "def get_order_handler(order_id: str):\n",
                        "    return {\"id\": order_id}\n",
                    ),
                ),
                (
                    "backend/test_orders.py",
                    concat!(
                        "from backend.orders import get_order_handler\n",
                        "def test_get_order_handler():\n    assert get_order_handler(\"1\")\n",
                        "def test_u1():\n    assert 1 == 1\n",
                        "def test_u2():\n    assert 2 == 2\n",
                        "def test_u3():\n    assert 3 == 3\n",
                    ),
                ),
            ]);
            let oa_path = dir_oa.path().join("spec/openapi.yaml");

            // 4a. Top-level `servers:` edit (outside indexed schema symbols) -> `schema-unbounded`.
            fs::write(&oa_path, openapi_yaml.replace("/api/v1", "/api/v2")).unwrap();
            let p_top = plan_for(&ws_oa, Some(&["pytest"]), false);
            assert_eq!(p_top.runners[0].mode, Mode::Full);
            assert!(
                p_top.runners[0].reasons.iter().any(|r| {
                    r.code == "schema-unbounded"
                        && r.message
                            .contains("schema file changed with no statically bounded test subset")
                }),
                "{:?}",
                reason_lines(&p_top.runners[0])
            );

            // 4b. Unlinked schema symbol `OrphanModel` (0 graph-linked tests) -> `schema-unbounded`.
            fs::write(
                &oa_path,
                openapi_yaml.replace("type: boolean", "type: integer"),
            )
            .unwrap();
            let p_orphan = plan_for(&ws_oa, Some(&["pytest"]), false);
            assert_eq!(p_orphan.runners[0].mode, Mode::Full);
            assert!(
                p_orphan.runners[0].reasons.iter().any(|r| {
                    r.code == "schema-unbounded"
                        && r.message.contains("OrphanModel")
                        && r.message
                            .contains("schema file changed with no statically bounded test subset")
                }),
                "{:?}",
                reason_lines(&p_orphan.runners[0])
            );

            // 4c. Mixed edit touching BOTH linked `Order` and unlinked `OrphanModel` -> `schema-unbounded`!
            fs::write(
                &oa_path,
                openapi_yaml
                    .replace("type: string", "type: number")
                    .replace("type: boolean", "type: integer"),
            )
            .unwrap();
            let p_mixed = plan_for(&ws_oa, Some(&["pytest"]), false);
            assert_eq!(p_mixed.runners[0].mode, Mode::Full);
            assert!(
                p_mixed.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-unbounded"),
                "{:?}",
                reason_lines(&p_mixed.runners[0])
            );

            // 4d. Removing a schema symbol (`OrphanModel`) -> `schema-unbounded`!
            let without_orphan = openapi_yaml.split("    OrphanModel:").next().unwrap();
            fs::write(&oa_path, without_orphan).unwrap();
            let p_rm_sym = plan_for(&ws_oa, Some(&["pytest"]), false);
            assert_eq!(p_rm_sym.runners[0].mode, Mode::Full);
            assert!(
                p_rm_sym.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-unbounded"),
                "{:?}",
                reason_lines(&p_rm_sym.runners[0])
            );

            // 4e. Deleting the schema file outright -> `schema-unbounded`!
            fs::remove_file(&oa_path).unwrap();
            let p_del = plan_for(&ws_oa, Some(&["pytest"]), false);
            assert_eq!(p_del.runners[0].mode, Mode::Full);
            assert!(
                p_del.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-unbounded"),
                "{:?}",
                reason_lines(&p_del.runners[0])
            );
        }
    }

    #[test]
    fn multi_runner_edge_cases_go_regex_pytest_special_paths_cargo_widen_and_nextest_filters() {
        // 1. Go `-run` pattern escaping & subtest slash semantics.
        assert_eq!(
            go_run_pattern(&["TestAlpha".into(), "TestBeta".into()]),
            "^(TestAlpha|TestBeta)$"
        );
        assert_eq!(go_run_pattern(&["TestA.B+C".into()]), "^(TestA\\.B\\+C)$");
        assert_eq!(
            go_run_pattern(&["TestSuite/case+1/sub.2".into()]),
            "^TestSuite$/^case\\+1$/^sub\\.2$"
        );
        assert_eq!(
            go_run_pattern(&["TestA/sub+1".into(), "TestB".into()]),
            "^(TestA|TestB)$"
        );

        // 2. pytest special file paths: leading `-` gets `./` prefix; `[...]` falls back safely;
        //    `-k` keeps command as given; `--collect-only` stays full/unknown.
        if Grammar::Python.is_available() {
            let tax_py = "def vat(n):\n    return n // 5\n";
            let (dir_pt, ws_pt) = git_repo(&[
                ("billing/tax.py", tax_py),
                (
                    "-edge/test_tax.py",
                    "from billing.tax import vat\ndef test_vat():\n    assert vat(10) == 2\n",
                ),
                ("tests/test_u1.py", "def test_u1():\n    assert 1 == 1\n"),
                ("tests/test_u2.py", "def test_u2():\n    assert 2 == 2\n"),
                ("tests/test_u3.py", "def test_u3():\n    assert 3 == 3\n"),
            ]);
            fs::write(
                dir_pt.path().join("billing/tax.py"),
                tax_py.replace("n // 5", "n * 2 // 10"),
            )
            .unwrap();
            let p_dash = plan_for(&ws_pt, Some(&["pytest"]), false);
            assert_eq!(
                p_dash.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_dash.runners[0])
            );
            assert_eq!(
                p_dash.runners[0].steps[0].argv,
                ["pytest", "./-edge/test_tax.py"]
            );

            // `-k` keeps command as given (`Mode::Command`).
            let p_k = plan_for(&ws_pt, Some(&["pytest", "-k", "vat and not slow"]), false);
            assert_eq!(p_k.runners[0].mode, Mode::Command);

            // `--collect-only` is non-run mode -> never narrowed.
            let p_co = plan_for(&ws_pt, Some(&["pytest", "--collect-only"]), false);
            assert_eq!(p_co.runners[0].mode, Mode::Full);
            assert_eq!(p_co.runners[0].reasons[0].code, "unknown-runner");

            // Bracketed directory path (`tests/v[1]/test_tax.py`) falls back with `ambiguous-filter`.
            let (dir_br, ws_br) = git_repo(&[
                ("billing/tax.py", tax_py),
                (
                    "tests/v[1]/test_tax.py",
                    "from billing.tax import vat\ndef test_vat():\n    assert vat(10) == 2\n",
                ),
                ("tests/test_u1.py", "def test_u1():\n    assert 1 == 1\n"),
                ("tests/test_u2.py", "def test_u2():\n    assert 2 == 2\n"),
                ("tests/test_u3.py", "def test_u3():\n    assert 3 == 3\n"),
            ]);
            fs::write(
                dir_br.path().join("billing/tax.py"),
                tax_py.replace("n // 5", "n * 2 // 10"),
            )
            .unwrap();
            let p_br = plan_for(&ws_br, Some(&["pytest"]), false);
            assert_eq!(p_br.runners[0].mode, Mode::Full);
            assert!(
                p_br.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "ambiguous-filter"),
                "{:?}",
                reason_lines(&p_br.runners[0])
            );
        }

        // 3. Cargo: merged `--lib` + `--bin` widen flags, integration `--test foo` target,
        //    and `nextest -E` staying `Mode::Command`.
        let lib_rs = concat!(
            "pub fn vat(n: u64) -> u64 { n / 5 }\n",
            "#[cfg(test)] mod tests {\n",
            "    #[test] fn lib_vat() { assert_eq!(super::vat(10), 2); }\n",
            "    #[test] fn u1() {}\n    #[test] fn u2() {}\n    #[test] fn u3() {}\n",
            "    #[test] fn u4() {}\n    #[test] fn u5() {}\n    #[test] fn u6() {}\n",
            "}\n",
        );
        let (dir_cg, ws_cg) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", lib_rs),
            (
                "src/main.rs",
                concat!(
                    "fn main() { println!(\"{}\", api::vat(10)); }\n",
                    "#[cfg(test)] mod tests {\n",
                    "    #[test] fn bin_vat() { assert_eq!(api::vat(20), 4); }\n",
                    "}\n",
                ),
            ),
            (
                "tests/flow.rs",
                "#[test] fn integration_vat() { assert_eq!(api::vat(50), 10); }\n",
            ),
        ]);
        fs::write(
            dir_cg.path().join("src/lib.rs"),
            lib_rs.replace("n / 5", "n * 20 / 100"),
        )
        .unwrap();
        let p_cg = plan_for(&ws_cg, Some(&["cargo", "test", "--offline"]), false);
        let r_cg = &p_cg.runners[0];
        assert_eq!(r_cg.mode, Mode::Subset, "{:?}", reason_lines(r_cg));
        let step = &r_cg.steps[0];
        assert_eq!(step.kind, StepKind::Filtered);
        assert!(step.argv.contains(&"--exact".to_owned()));
        assert!(step.argv.contains(&"--lib".to_owned()));
        assert!(step.argv.contains(&"--bin".to_owned()));
        assert!(step.argv.contains(&"--test".to_owned()));
        assert!(step.argv.contains(&"flow".to_owned()));
        // Widening key `"api"` (shared by `--lib` and `--bin api`) MUST preserve BOTH targets!
        let api_widen = step.widen.get("api").expect("api widen flags");
        assert!(
            api_widen.contains(&"--lib".to_owned()) && api_widen.contains(&"--bin".to_owned()),
            "widen flags for shared lib+bin target key dropped a target: {api_widen:?}"
        );
        assert_eq!(
            step.names.get("flow").map(Vec::as_slice),
            Some(&["integration_vat".to_owned()][..])
        );

        // `cargo nextest run -E 'package(api)'` stays `Mode::Command`.
        let p_nx_e = plan_for(
            &ws_cg,
            Some(&["cargo", "nextest", "run", "-E", "package(api)"]),
            false,
        );
        assert_eq!(p_nx_e.runners[0].mode, Mode::Command);

        // 4. Bazel: migration file forces conservative `schema-migration` full-suite fallback.
        let (dir_bz, ws_bz) = git_repo(&[
            ("MODULE.bazel", "module(name = \"demo\")\n"),
            (
                "BUILD.bazel",
                "sh_test(name = \"a_test\", srcs = [\"a.sh\"])\nsh_test(name = \"b_test\", srcs = [\"b.sh\"])\n",
            ),
            ("a.sh", "#!/bin/sh\nexit 0\n"),
            ("b.sh", "#!/bin/sh\nexit 0\n"),
            ("migrations/001_init.sql", "CREATE TABLE t (id INT);\n"),
        ]);
        fs::write(
            dir_bz.path().join("migrations/001_init.sql"),
            "CREATE TABLE t (id BIGINT);\n",
        )
        .unwrap();
        let p_bz = plan_for(&ws_bz, Some(&["bazel", "test", "//..."]), false);
        assert_eq!(p_bz.runners[0].mode, Mode::Full);
        assert!(
            p_bz.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "schema-migration"),
            "{:?}",
            reason_lines(&p_bz.runners[0])
        );
    }

    #[test]
    fn ctest_selects_affected_targets_through_cmake_links_and_headers_and_falls_back_soundly() {
        let math_hpp = "int vat(int n);\n";
        let math_cpp = "#include \"math.hpp\"\nint vat(int n) { return n / 5; }\n";
        let base_cmake = concat!(
            "cmake_minimum_required(VERSION 3.16)\n",
            "project(shop CXX)\n",
            "enable_testing()\n",
            "add_library(math STATIC src/math.cpp)\n",
            "target_include_directories(math PUBLIC ${CMAKE_CURRENT_SOURCE_DIR}/include)\n",
            "add_library(shop::math ALIAS math)\n",
            "add_library(other STATIC src/other.cpp)\n",
            "add_executable(math_test tests/math_test.cpp)\n",
            "target_link_libraries(math_test PRIVATE shop::math)\n",
            "add_test(NAME math.vat COMMAND $<TARGET_FILE:math_test>)\n",
            "add_subdirectory(sub)\n",
        );
        let sub_cmake = concat!(
            "add_executable(other_test other_test.cpp)\n",
            "target_link_libraries(other_test PRIVATE other)\n",
            "add_test(NAME other_test COMMAND other_test)\n",
            "add_executable(extra_test extra_test.cpp)\n",
            "target_link_libraries(extra_test PRIVATE other)\n",
            "add_test(NAME extra_test COMMAND extra_test)\n",
        );
        let (dir, ws) = git_repo(&[
            ("CMakeLists.txt", base_cmake),
            ("sub/CMakeLists.txt", sub_cmake),
            ("CMakePresets.json", "{\"version\": 6}\n"),
            ("cmake/helpers.cmake", "# helper\n"),
            ("include/math.hpp", math_hpp),
            ("src/math.cpp", math_cpp),
            ("src/other.cpp", "int other_fn() { return 1; }\n"),
            (
                "tests/math_test.cpp",
                "#include \"math.hpp\"\nint main() { return vat(10) == 2 ? 0 : 1; }\n",
            ),
            ("sub/other_test.cpp", "int main() { return 0; }\n"),
            ("sub/extra_test.cpp", "int main() { return 0; }\n"),
        ]);

        // 1. Source edit (`src/math.cpp`) -> regex-escaped `-R ^(math\.vat)$`, preserving flags.
        fs::write(
            dir.path().join("src/math.cpp"),
            math_cpp.replace("n / 5", "n * 2 / 10"),
        )
        .unwrap();
        let p_src = plan_for(
            &ws,
            Some(&["ctest", "--test-dir", "build", "--output-on-failure"]),
            false,
        );
        let r_src = &p_src.runners[0];
        assert_eq!(r_src.runner, Kind::Ctest);
        assert_eq!(r_src.mode, Mode::Subset, "{:?}", reason_lines(r_src));
        assert_eq!(r_src.indexed, 3);
        assert_eq!(r_src.selected, 1);
        assert_eq!(
            r_src.steps[0].argv,
            [
                "ctest",
                "--test-dir",
                "build",
                "--output-on-failure",
                "-R",
                "^(math\\.vat)$"
            ]
        );
        assert_eq!(
            r_src.steps[0].names.get("*").map(Vec::as_slice),
            Some(&["math.vat".to_owned()][..])
        );

        // Incompatible CTest filter flags keep Mode::Command.
        for cmd in [
            &["ctest", "-R", "math"][..],
            &["ctest", "--rerun-failed"][..],
            &["ctest", "-E", "other"][..],
            &["ctest", "-L", "unit"][..],
            &["ctest", "-I", "1,2"][..],
        ] {
            let p_cmd = plan_for(&ws, Some(cmd), false);
            assert_eq!(p_cmd.runners[0].mode, Mode::Command, "{cmd:?}");
        }
        fs::write(dir.path().join("src/math.cpp"), math_cpp).unwrap();

        // 2. Header-only edit (`include/math.hpp`, NOT listed in add_library!) -> traced via `#include`!
        fs::write(
            dir.path().join("include/math.hpp"),
            "int vat(int n);\nint fee(int n);\n",
        )
        .unwrap();
        let p_hdr = plan_for(&ws, None, false);
        assert_eq!(p_hdr.runners[0].runner, Kind::Ctest);
        assert_eq!(
            p_hdr.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_hdr.runners[0])
        );
        assert_eq!(
            p_hdr.runners[0].steps[0].argv,
            ["ctest", "-R", "^(math\\.vat)$"]
        );
        fs::write(dir.path().join("include/math.hpp"), math_hpp).unwrap();

        // 3. Conservative fallbacks: `CMakeLists.txt`, `*.cmake`, `CMakePresets.json`.
        for (rel, content) in [
            ("CMakeLists.txt", format!("{base_cmake}# updated\n")),
            ("cmake/helpers.cmake", "# updated\n".to_owned()),
            ("CMakePresets.json", "{\"version\": 7}\n".to_owned()),
        ] {
            let orig = fs::read_to_string(dir.path().join(rel)).unwrap();
            fs::write(dir.path().join(rel), content).unwrap();
            let p_cfg = plan_for(&ws, Some(&["ctest"]), false);
            assert_eq!(p_cfg.runners[0].mode, Mode::Full, "{rel}");
            assert!(
                p_cfg.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "workspace-config"),
                "{rel}: {:?}",
                reason_lines(&p_cfg.runners[0])
            );
            fs::write(dir.path().join(rel), orig).unwrap();
        }

        // 4. Dynamic registration (`gtest_discover_tests` / `catch_discover_tests`) -> full fallback!
        for discovery in [
            "gtest_discover_tests(math_test)\n",
            "catch_discover_tests(math_test)\n",
        ] {
            let (dir_dyn, ws_dyn) = git_repo(&[
                ("CMakeLists.txt", &format!("{base_cmake}{discovery}")),
                ("sub/CMakeLists.txt", sub_cmake),
                ("include/math.hpp", math_hpp),
                ("src/math.cpp", math_cpp),
                ("src/other.cpp", "int other_fn() { return 1; }\n"),
                (
                    "tests/math_test.cpp",
                    "#include \"math.hpp\"\nint main() { return 0; }\n",
                ),
                ("sub/other_test.cpp", "int main() { return 0; }\n"),
                ("sub/extra_test.cpp", "int main() { return 0; }\n"),
            ]);
            fs::write(
                dir_dyn.path().join("src/math.cpp"),
                math_cpp.replace("n / 5", "n / 4"),
            )
            .unwrap();
            let p_dyn = plan_for(&ws_dyn, Some(&["ctest"]), false);
            assert_eq!(p_dyn.runners[0].mode, Mode::Full, "{discovery}");
            assert!(
                p_dyn.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "cmake-dynamic"),
                "{discovery}: {:?}",
                reason_lines(&p_dyn.runners[0])
            );
        }
    }

    #[test]
    fn sbt_selects_affected_scala_suites_and_falls_back_conservatively() {
        if !Grammar::Scala.is_available() {
            return;
        }
        let tax_scala = concat!(
            "package com.acme.billing\n\n",
            "object Tax {\n",
            "  def vat(n: Int): Int = n / 5\n",
            "}\n",
        );
        let build_sbt = "name := \"shop\"\nscalaVersion := \"3.4.2\"\n";
        let (dir, ws) = git_repo(&[
            ("build.sbt", build_sbt),
            ("project/build.properties", "sbt.version=1.10.2\n"),
            ("src/main/scala/com/acme/billing/Tax.scala", tax_scala),
            (
                "src/main/scala/com/acme/billing/Fee.scala",
                "package com.acme.billing\nobject Fee {\n  def flat(): Int = 10\n}\n",
            ),
            (
                "src/test/scala/com/acme/billing/TaxSpec.scala",
                concat!(
                    "package com.acme.billing\n",
                    "class TaxSpec {\n",
                    "  test(\"computes vat\") {\n",
                    "    assert(Tax.vat(10) == 2)\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "src/test/scala/com/acme/billing/FeeSpec.scala",
                concat!(
                    "package com.acme.billing\n",
                    "class FeeSpec {\n",
                    "  test(\"flat fee\") {\n",
                    "    assert(Fee.flat() == 10)\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "src/test/scala/com/acme/billing/OtherSpec.scala",
                concat!(
                    "package com.acme.billing\n",
                    "class OtherSpec {\n",
                    "  test(\"unrelated\") {\n",
                    "    assert(1 == 1)\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "src/test/scala/com/acme/billing/TestHelper.scala",
                "package com.acme.billing\ntrait TestHelper { def zero: Int = 0 }\n",
            ),
        ]);

        // 1. Editing `Tax.scala` selects ONLY `com.acme.billing.TaxSpec` via `testOnly`.
        fs::write(
            dir.path().join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala.replace("n / 5", "n * 2 / 10"),
        )
        .unwrap();
        let p_auto = plan_for(&ws, None, false);
        let r = &p_auto.runners[0];
        assert_eq!(r.runner, Kind::Sbt);
        assert_eq!(r.mode, Mode::Subset, "{:?}", reason_lines(r));
        assert_eq!(r.indexed, 3);
        assert_eq!(r.selected, 1);
        assert_eq!(
            r.steps[0].argv,
            ["sbt", "testOnly com.acme.billing.TaxSpec"]
        );

        // Explicit flags (`--batch clean test`) are preserved around `testOnly`.
        let p_batch = plan_for(&ws, Some(&["sbt", "--batch", "clean", "test"]), false);
        assert_eq!(p_batch.runners[0].mode, Mode::Subset);
        assert_eq!(
            p_batch.runners[0].steps[0].argv,
            [
                "sbt",
                "--batch",
                "clean",
                "testOnly com.acme.billing.TaxSpec"
            ]
        );

        // `sbt testOnly ...`, `sbt testQuick`, `sbt core/test` stay Mode::Command.
        for cmd in [
            &["sbt", "testOnly com.acme.billing.TaxSpec"][..],
            &["sbt", "testQuick"][..],
            &["sbt", "core/test"][..],
        ] {
            let p_cmd = plan_for(&ws, Some(cmd), false);
            assert_eq!(p_cmd.runners[0].mode, Mode::Command, "{cmd:?}");
        }
        fs::write(
            dir.path().join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala,
        )
        .unwrap();

        // 2. Editing `build.sbt`, `project/build.properties`, or shared `TestHelper.scala` falls back!
        for (rel, content, expected_code) in [
            (
                "build.sbt",
                format!("{build_sbt}// comment\n"),
                "workspace-config",
            ),
            (
                "project/build.properties",
                "sbt.version=1.10.3\n".to_owned(),
                "workspace-config",
            ),
            (
                "src/test/scala/com/acme/billing/TestHelper.scala",
                "package com.acme.billing\ntrait TestHelper { def zero: Int = 1 }\n".to_owned(),
                "test-config",
            ),
        ] {
            let orig = fs::read_to_string(dir.path().join(rel)).unwrap();
            fs::write(dir.path().join(rel), content).unwrap();
            let p_fb = plan_for(&ws, Some(&["sbt", "test"]), false);
            assert_eq!(p_fb.runners[0].mode, Mode::Full, "{rel}");
            assert!(
                p_fb.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == expected_code),
                "{rel}: {:?}",
                reason_lines(&p_fb.runners[0])
            );
            fs::write(dir.path().join(rel), orig).unwrap();
        }

        // 3. Multi-project `.aggregate(...)` in `build.sbt` falls back with `multi-module`.
        let (dir_mp, ws_mp) = git_repo(&[
            (
                "build.sbt",
                "lazy val root = (project in file(\".\")).aggregate(core)\nlazy val core = project in file(\"core\")\n",
            ),
            ("src/main/scala/com/acme/billing/Tax.scala", tax_scala),
            (
                "src/test/scala/com/acme/billing/TaxSpec.scala",
                "package com.acme.billing\nclass TaxSpec { test(\"vat\") { assert(Tax.vat(10) == 2) } }\n",
            ),
            (
                "src/test/scala/com/acme/billing/OtherSpec.scala",
                "package com.acme.billing\nclass OtherSpec { test(\"ok\") { assert(true) } }\n",
            ),
        ]);
        fs::write(
            dir_mp
                .path()
                .join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala.replace("n / 5", "n / 4"),
        )
        .unwrap();
        let p_mp = plan_for(&ws_mp, Some(&["sbt", "test"]), false);
        assert_eq!(p_mp.runners[0].mode, Mode::Full);
        assert!(
            p_mp.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "multi-module"),
            "{:?}",
            reason_lines(&p_mp.runners[0])
        );
    }

    #[test]
    fn modern_rust_tests_and_orm_sql_schema_edges_select_sound_subsets() {
        // 1. Rust `#[tokio::test]`, `#[sqlx::test]`, `proptest!`, `#[rstest]`, and `#[test_case]`.
        let lib_rs = concat!(
            "pub fn vat_tokio(n: u64) -> u64 { n / 5 }\n",
            "pub fn vat_sqlx(n: u64) -> u64 { n / 10 }\n",
            "pub fn vat_prop(n: u64) -> u64 { n / 4 }\n",
            "pub fn vat_rstest(n: u64) -> u64 { n / 2 }\n",
            "pub fn vat_case(n: u64) -> u64 { n / 3 }\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n",
            "    #[tokio::test(flavor = \"multi_thread\")]\n",
            "    async fn t_tokio() { assert_eq!(vat_tokio(10), 2); }\n",
            "    #[sqlx::test(fixtures(\"orders\"))]\n",
            "    async fn t_sqlx() { assert_eq!(vat_sqlx(20), 2); }\n",
            "    proptest::proptest! {\n",
            "        #[test]\n",
            "        fn prop_vat(n in 0u64..100u64) {\n",
            "            assert_eq!(vat_prop(n), n / 4);\n",
            "        }\n",
            "    }\n",
            "    #[rstest::rstest]\n",
            "    fn t_rstest() { assert_eq!(vat_rstest(8), 4); }\n",
            "    #[test_case::test_case(9 => 3)]\n",
            "    fn t_test_case(x: u64) -> u64 { vat_case(x) }\n",
            "    #[test] fn u1() {}\n",
            "    #[test] fn u2() {}\n",
            "    #[test] fn u3() {}\n",
            "}\n",
        );
        let (dir, ws) = git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"modern_rust\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", lib_rs),
        ]);

        // Plain exact-name test macros (`#[tokio::test]`, `#[sqlx::test]`, `proptest!`) keep `--exact`.
        for (old, new, expected_test) in [
            ("n / 5", "n * 2 / 10", "tests::t_tokio"),
            ("n / 10", "n * 1 / 10", "tests::t_sqlx"),
            (
                "pub fn vat_prop(n: u64) -> u64 { n / 4 }",
                "pub fn vat_prop(n: u64) -> u64 { n >> 2 }",
                "tests::prop_vat",
            ),
        ] {
            fs::write(dir.path().join("src/lib.rs"), lib_rs.replace(old, new)).unwrap();
            let p = plan_for(&ws, Some(&["cargo", "test", "--offline"]), false);
            let r = &p.runners[0];
            assert_eq!(
                r.mode,
                Mode::Subset,
                "{expected_test}: {:?}",
                reason_lines(r)
            );
            let argv = &r.steps[0].argv;
            assert!(
                argv.contains(&expected_test.to_owned()),
                "{expected_test}: {argv:?}"
            );
            assert!(
                argv.contains(&"--exact".to_owned()),
                "{expected_test} should use --exact: {argv:?}"
            );
            fs::write(dir.path().join("src/lib.rs"), lib_rs).unwrap();
        }

        // Parameterized `#[rstest]` and `#[test_case]` omit `--exact` so generated sub-cases run!
        for (old, new, expected_test) in [
            ("n / 2", "n >> 1", "tests::t_rstest"),
            ("n / 3", "n / 3 + 0", "tests::t_test_case"),
        ] {
            fs::write(dir.path().join("src/lib.rs"), lib_rs.replace(old, new)).unwrap();
            let p = plan_for(&ws, Some(&["cargo", "test", "--offline"]), false);
            let r = &p.runners[0];
            assert_eq!(
                r.mode,
                Mode::Subset,
                "{expected_test}: {:?}",
                reason_lines(r)
            );
            let argv = &r.steps[0].argv;
            assert!(
                argv.contains(&expected_test.to_owned()),
                "{expected_test}: {argv:?}"
            );
            assert!(
                !argv.contains(&"--exact".to_owned()),
                "{expected_test} must omit --exact for parameterized cases: {argv:?}"
            );
            fs::write(dir.path().join("src/lib.rs"), lib_rs).unwrap();
        }

        // 2. Rust `sqlx` / `sea_orm` / `diesel` -> `.sql` schema table edits select bounded subsets,
        //    while `diesel.toml` / `.sqlx/` / `migrations/` fall back conservatively!
        if Grammar::Sql.is_available() {
            let schema_sql = concat!(
                "CREATE TABLE purchase_orders (\n",
                "  id BIGINT PRIMARY KEY,\n",
                "  total_cents INTEGER NOT NULL\n",
                ");\n\n",
                "CREATE TABLE billing_invoices (\n",
                "  id BIGINT PRIMARY KEY,\n",
                "  status TEXT NOT NULL\n",
                ");\n\n",
                "CREATE TABLE warehouse_shipments (\n",
                "  id BIGINT PRIMARY KEY,\n",
                "  carrier TEXT NOT NULL\n",
                ");\n",
            );
            let (dir_orm, ws_orm) = git_repo(&[
                (
                    "Cargo.toml",
                    "[package]\nname = \"orm_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("db/schema.sql", schema_sql),
                (
                    "migrations/001_init.sql",
                    "ALTER TABLE purchase_orders ADD COLUMN note TEXT;\n",
                ),
                (
                    "src/lib.rs",
                    concat!(
                        "pub async fn fetch_order(pool: &Pool) {\n",
                        "    let _ = sqlx::query!(\"SELECT id FROM purchase_orders\");\n",
                        "}\n",
                        "#[sea_orm(table_name = \"billing_invoices\")]\n",
                        "pub struct InvoiceModel { pub id: i64 }\n",
                        "pub fn load_invoice(m: InvoiceModel) -> i64 { m.id }\n",
                        "#[diesel(table_name = crate::schema::warehouse_shipments)]\n",
                        "pub struct ShipmentRow { pub id: i64 }\n",
                        "pub fn load_shipment(s: ShipmentRow) -> i64 { s.id }\n",
                        "#[cfg(test)]\n",
                        "mod tests {\n",
                        "    use super::*;\n",
                        "    #[sqlx::test]\n",
                        "    async fn test_orders_sqlx() { fetch_order(todo!()).await; }\n",
                        "    #[test]\n",
                        "    fn test_invoices_sea_orm() { let _ = load_invoice(InvoiceModel { id: 1 }); }\n",
                        "    #[test]\n",
                        "    fn test_shipments_diesel() { let _ = load_shipment(ShipmentRow { id: 1 }); }\n",
                        "    #[test] fn u1() {}\n",
                        "    #[test] fn u2() {}\n",
                        "    #[test] fn u3() {}\n",
                        "}\n",
                    ),
                ),
            ]);

            for (old, new, expected_test, excluded_test) in [
                (
                    "total_cents INTEGER NOT NULL",
                    "total_cents BIGINT NOT NULL",
                    "tests::test_orders_sqlx",
                    "tests::test_invoices_sea_orm",
                ),
                (
                    "status TEXT NOT NULL",
                    "status VARCHAR(32) NOT NULL",
                    "tests::test_invoices_sea_orm",
                    "tests::test_orders_sqlx",
                ),
                (
                    "carrier TEXT NOT NULL",
                    "carrier VARCHAR(64) NOT NULL",
                    "tests::test_shipments_diesel",
                    "tests::test_orders_sqlx",
                ),
            ] {
                fs::write(
                    dir_orm.path().join("db/schema.sql"),
                    schema_sql.replace(old, new),
                )
                .unwrap();
                let p = plan_for(&ws_orm, Some(&["cargo", "test", "--offline"]), false);
                let r = &p.runners[0];
                assert_eq!(
                    r.mode,
                    Mode::Subset,
                    "{expected_test}: {:?}",
                    reason_lines(r)
                );
                assert!(
                    r.steps[0].argv.contains(&expected_test.to_owned()),
                    "{expected_test}: {:?}",
                    r.steps[0].argv
                );
                assert!(
                    !r.steps[0].argv.contains(&excluded_test.to_owned()),
                    "{expected_test} should not pull in {excluded_test}: {:?}",
                    r.steps[0].argv
                );
                fs::write(dir_orm.path().join("db/schema.sql"), schema_sql).unwrap();
            }

            // Migration edit -> conservative `schema-migration` fallback!
            fs::write(
                dir_orm.path().join("migrations/001_init.sql"),
                "ALTER TABLE purchase_orders ADD COLUMN memo TEXT;\n",
            )
            .unwrap();
            let p_mig = plan_for(&ws_orm, Some(&["cargo", "test", "--offline"]), false);
            assert_eq!(p_mig.runners[0].mode, Mode::Full);
            assert!(
                p_mig.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-migration"),
                "{:?}",
                reason_lines(&p_mig.runners[0])
            );
            fs::write(
                dir_orm.path().join("migrations/001_init.sql"),
                "ALTER TABLE purchase_orders ADD COLUMN note TEXT;\n",
            )
            .unwrap();

            // `diesel.toml` and `.sqlx/` cache changes fall back with `schema-codegen`.
            for (rel, body) in [
                ("diesel.toml", "[print_schema]\nfile = \"src/schema.rs\"\n"),
                (".sqlx/query-1.json", "{\"db_name\":\"PostgreSQL\"}\n"),
            ] {
                let full_path = dir_orm.path().join(rel);
                if let Some(parent) = full_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&full_path, body).unwrap();
                let p_cg = plan_for(&ws_orm, Some(&["cargo", "test", "--offline"]), false);
                assert_eq!(p_cg.runners[0].mode, Mode::Full, "{rel}");
                assert!(
                    p_cg.runners[0]
                        .reasons
                        .iter()
                        .any(|r| r.code == "schema-codegen"),
                    "{rel}: {:?}",
                    reason_lines(&p_cg.runners[0])
                );
                fs::remove_file(&full_path).unwrap();
            }
        }
    }

    #[test]
    fn nextjs_sveltekit_routes_and_openapi31_webhooks_and_prisma_at_map_selection() {
        if !Grammar::TypeScript.is_available() {
            return;
        }
        // 1. Next.js App Router (`src/app/(shop)/api/orders/[id]/route.ts`) &
        //    SvelteKit (`src/routes/(shop)/api/items/[id]/+server.ts`) bounded subsets
        //    + conservative fallback on `next.config.*`, `svelte.config.*`, `middleware.ts`,
        //    and `hooks.server.ts`!
        let next_route = concat!(
            "export async function GET(req: Request) {\n",
            "  return Response.json({ ok: true });\n",
            "}\n",
        );
        let svelte_route = concat!(
            "export async function POST(event: any) {\n",
            "  return new Response('created', { status: 201 });\n",
            "}\n",
        );
        let (dir_fw, ws_fw) = git_repo(&[
            (
                "package.json",
                "{\"name\":\"web\",\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
            ),
            (
                "next.config.mjs",
                "export default { reactStrictMode: true };\n",
            ),
            ("svelte.config.js", "export default { kit: {} };\n"),
            (
                "src/middleware.ts",
                "export function middleware() { return null; }\n",
            ),
            (
                "src/hooks.server.ts",
                "export async function handle({ event, resolve }: any) { return resolve(event); }\n",
            ),
            ("src/app/(shop)/api/orders/[id]/route.ts", next_route),
            ("src/routes/(shop)/api/items/[id]/+server.ts", svelte_route),
            (
                "src/orders.test.ts",
                concat!(
                    "import { test, expect } from 'vitest';\n",
                    "test('fetches nextjs order', async () => {\n",
                    "  const res = await fetch('/api/orders/42');\n",
                    "  expect(res).toBeTruthy();\n",
                    "});\n",
                ),
            ),
            (
                "src/items.test.ts",
                concat!(
                    "import { test, expect } from 'vitest';\n",
                    "test('posts sveltekit item', async () => {\n",
                    "  const res = await fetch('/api/items/7', { method: 'POST' });\n",
                    "  expect(res).toBeTruthy();\n",
                    "});\n",
                ),
            ),
            (
                "src/unrelated.test.ts",
                "import { test, expect } from 'vitest';\ntest('u1', () => { expect(1).toBe(1); });\n",
            ),
            (
                "src/unrelated2.test.ts",
                "import { test, expect } from 'vitest';\ntest('u2', () => { expect(2).toBe(2); });\n",
            ),
        ]);

        // Editing Next.js `route.ts` with route-only `fetch(...)` coverage falls back
        // honestly with `inferred-only` (rather than dropping dynamic/non-literal callers),
        // while `--no-fallback` still surfaces `src/orders.test.ts` as possible.
        fs::write(
            dir_fw
                .path()
                .join("src/app/(shop)/api/orders/[id]/route.ts"),
            next_route.replace("ok: true", "ok: true, v: 2"),
        )
        .unwrap();
        let p_next = plan_for(&ws_fw, Some(&["vitest", "run"]), false);
        assert_eq!(
            p_next.runners[0].mode,
            Mode::Full,
            "{:?}",
            reason_lines(&p_next.runners[0])
        );
        assert!(
            p_next.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "inferred-only"),
            "{:?}",
            reason_lines(&p_next.runners[0])
        );
        let p_next_nf = plan_for(&ws_fw, Some(&["vitest", "run"]), true);
        assert_eq!(p_next_nf.runners[0].mode, Mode::LowConfidence);
        assert_eq!(
            p_next_nf.runners[0].steps[0].argv,
            ["vitest", "run", "src/orders.test.ts"]
        );
        fs::write(
            dir_fw
                .path()
                .join("src/app/(shop)/api/orders/[id]/route.ts"),
            next_route,
        )
        .unwrap();

        // Editing SvelteKit `+server.ts` with route-only `fetch(...)` coverage falls back
        // honestly with `inferred-only`, while `--no-fallback` surfaces `src/items.test.ts`.
        fs::write(
            dir_fw
                .path()
                .join("src/routes/(shop)/api/items/[id]/+server.ts"),
            svelte_route.replace("201", "202"),
        )
        .unwrap();
        let p_sv = plan_for(&ws_fw, Some(&["vitest", "run"]), false);
        assert_eq!(
            p_sv.runners[0].mode,
            Mode::Full,
            "{:?}",
            reason_lines(&p_sv.runners[0])
        );
        assert!(
            p_sv.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "inferred-only"),
            "{:?}",
            reason_lines(&p_sv.runners[0])
        );
        let p_sv_nf = plan_for(&ws_fw, Some(&["vitest", "run"]), true);
        assert_eq!(p_sv_nf.runners[0].mode, Mode::LowConfidence);
        assert_eq!(
            p_sv_nf.runners[0].steps[0].argv,
            ["vitest", "run", "src/items.test.ts"]
        );
        fs::write(
            dir_fw
                .path()
                .join("src/routes/(shop)/api/items/[id]/+server.ts"),
            svelte_route,
        )
        .unwrap();

        // Explicit direct-import test of a Next.js `route.ts` / SvelteKit `+server.ts`
        // handler STILL selects a sound `Mode::Subset`!
        let (dir_direct, ws_direct) = git_repo(&[
            (
                "package.json",
                "{\"name\":\"web-direct\",\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
            ),
            ("src/app/(shop)/api/orders/[id]/route.ts", next_route),
            ("src/routes/(shop)/api/items/[id]/+server.ts", svelte_route),
            (
                "src/orders.test.ts",
                concat!(
                    "import { test, expect } from 'vitest';\n",
                    "import { GET } from './app/(shop)/api/orders/[id]/route';\n",
                    "test('direct imports nextjs order handler', async () => {\n",
                    "  const res = await GET(new Request('http://localhost/api/orders/42'));\n",
                    "  expect(res).toBeTruthy();\n",
                    "});\n",
                ),
            ),
            (
                "src/items.test.ts",
                concat!(
                    "import { test, expect } from 'vitest';\n",
                    "import { POST } from './routes/(shop)/api/items/[id]/+server';\n",
                    "test('direct imports sveltekit item handler', async () => {\n",
                    "  const res = await POST({});\n",
                    "  expect(res).toBeTruthy();\n",
                    "});\n",
                ),
            ),
            (
                "src/unrelated.test.ts",
                "import { test, expect } from 'vitest';\ntest('u1', () => { expect(1).toBe(1); });\n",
            ),
            (
                "src/unrelated2.test.ts",
                "import { test, expect } from 'vitest';\ntest('u2', () => { expect(2).toBe(2); });\n",
            ),
        ]);
        fs::write(
            dir_direct
                .path()
                .join("src/app/(shop)/api/orders/[id]/route.ts"),
            next_route.replace("ok: true", "ok: true, v: 2"),
        )
        .unwrap();
        let p_next_direct = plan_for(&ws_direct, Some(&["vitest", "run"]), false);
        assert_eq!(
            p_next_direct.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_next_direct.runners[0])
        );
        assert_eq!(
            p_next_direct.runners[0].steps[0].argv,
            ["vitest", "run", "src/orders.test.ts"]
        );
        fs::write(
            dir_direct
                .path()
                .join("src/app/(shop)/api/orders/[id]/route.ts"),
            next_route,
        )
        .unwrap();
        fs::write(
            dir_direct
                .path()
                .join("src/routes/(shop)/api/items/[id]/+server.ts"),
            svelte_route.replace("201", "202"),
        )
        .unwrap();
        let p_sv_direct = plan_for(&ws_direct, Some(&["vitest", "run"]), false);
        assert_eq!(
            p_sv_direct.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_sv_direct.runners[0])
        );
        assert_eq!(
            p_sv_direct.runners[0].steps[0].argv,
            ["vitest", "run", "src/items.test.ts"]
        );

        // Conservative fallback on `next.config.mjs`, `svelte.config.js`, `src/middleware.ts`, `src/hooks.server.ts`.
        for (rel, updated) in [
            (
                "next.config.mjs",
                "export default { reactStrictMode: false };\n",
            ),
            (
                "svelte.config.js",
                "export default { kit: { paths: { base: '/app' } } };\n",
            ),
            (
                "src/middleware.ts",
                "export function middleware() { return Response.redirect('/login'); }\n",
            ),
            (
                "src/hooks.server.ts",
                "export async function handle({ event, resolve }: any) { return resolve(event); } // auth\n",
            ),
        ] {
            let orig = fs::read_to_string(dir_fw.path().join(rel)).unwrap();
            fs::write(dir_fw.path().join(rel), updated).unwrap();
            let p_cfg = plan_for(&ws_fw, Some(&["vitest", "run"]), false);
            assert_eq!(p_cfg.runners[0].mode, Mode::Full, "{rel}");
            assert!(
                p_cfg.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "workspace-config"),
                "{rel}: {:?}",
                reason_lines(&p_cfg.runners[0])
            );
            fs::write(dir_fw.path().join(rel), orig).unwrap();
        }

        // Uncalled exported route handler (`DELETE`) in `route.ts` falls back conservatively (`no-tests`).
        fs::write(
            dir_fw.path().join("src/app/(shop)/api/orders/[id]/route.ts"),
            format!(
                "{next_route}export async function DELETE() {{ return new Response(null, {{ status: 204 }}); }}\n"
            ),
        )
        .unwrap();
        let p_uncalled = plan_for(&ws_fw, Some(&["vitest", "run"]), false);
        assert_eq!(p_uncalled.runners[0].mode, Mode::Full);
        assert!(
            p_uncalled.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "no-tests"),
            "{:?}",
            reason_lines(&p_uncalled.runners[0])
        );
        fs::write(
            dir_fw
                .path()
                .join("src/app/(shop)/api/orders/[id]/route.ts"),
            next_route,
        )
        .unwrap();

        // Polyglot isolation: `next.config.mjs` / `middleware.ts` do not pollute Cargo/Pytest.
        assert!(!concerns(Kind::Cargo, "next.config.mjs", "next.config.mjs"));
        assert!(!concerns(
            Kind::Pytest,
            "svelte.config.js",
            "svelte.config.js"
        ));
        assert!(!concerns(Kind::Cargo, "middleware.ts", "src/middleware.ts"));
        assert!(!concerns(
            Kind::Pytest,
            "hooks.server.ts",
            "src/hooks.server.ts"
        ));
        assert!(concerns(Kind::Vitest, "next.config.mjs", "next.config.mjs"));
        assert!(concerns(
            Kind::Jest,
            "hooks.server.ts",
            "src/hooks.server.ts"
        ));

        // 2. OpenAPI 3.1 `webhooks` bounded subset vs unlinked webhook fallback!
        let openapi_31 = concat!(
            "openapi: 3.1.0\n",
            "info:\n",
            "  title: Shop\n",
            "  version: 1.0.0\n",
            "webhooks:\n",
            "  orderCreated:\n",
            "    post:\n",
            "      operationId: onOrderCreated\n",
            "      requestBody:\n",
            "        content:\n",
            "          application/json:\n",
            "            schema:\n",
            "              $ref: '#/components/schemas/OrderWebhookPayload'\n",
            "components:\n",
            "  schemas:\n",
            "    OrderWebhookPayload:\n",
            "      type: object\n",
            "      properties:\n",
            "        orderId:\n",
            "          type: string\n",
            "    UnusedWebhookPayload:\n",
            "      type: object\n",
            "      properties:\n",
            "        flag:\n",
            "          type: boolean\n",
        );
        let (dir_wh, ws_wh) = git_repo(&[
            (
                "package.json",
                "{\"name\":\"hooks\",\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
            ),
            ("spec/webhooks.yaml", openapi_31),
            (
                "src/webhook.ts",
                concat!(
                    "export function handleWebhook(payload: OrderWebhookPayload) {\n",
                    "  return payload.orderId;\n",
                    "}\n",
                ),
            ),
            (
                "src/webhook.test.ts",
                concat!(
                    "import { test, expect } from 'vitest';\n",
                    "import { handleWebhook } from './webhook';\n",
                    "test('handles orderCreated webhook', () => {\n",
                    "  expect(handleWebhook({ orderId: '1' } as any)).toBe('1');\n",
                    "});\n",
                ),
            ),
            (
                "src/u1.test.ts",
                "import { test, expect } from 'vitest';\ntest('u1', () => { expect(1).toBe(1); });\n",
            ),
            (
                "src/u2.test.ts",
                "import { test, expect } from 'vitest';\ntest('u2', () => { expect(2).toBe(2); });\n",
            ),
        ]);
        fs::write(
            dir_wh.path().join("spec/webhooks.yaml"),
            openapi_31.replace("type: string", "type: integer"),
        )
        .unwrap();
        let p_wh = plan_for(&ws_wh, Some(&["vitest", "run"]), false);
        assert_eq!(
            p_wh.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_wh.runners[0])
        );
        assert_eq!(
            p_wh.runners[0].steps[0].argv,
            ["vitest", "run", "src/webhook.test.ts"]
        );

        // Editing unlinked `UnusedWebhookPayload` falls back conservatively with `schema-unbounded`.
        fs::write(
            dir_wh.path().join("spec/webhooks.yaml"),
            openapi_31.replace("type: boolean", "type: string"),
        )
        .unwrap();
        let p_wh_unlinked = plan_for(&ws_wh, Some(&["vitest", "run"]), false);
        assert_eq!(p_wh_unlinked.runners[0].mode, Mode::Full);
        assert!(
            p_wh_unlinked.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "schema-unbounded"),
            "{:?}",
            reason_lines(&p_wh_unlinked.runners[0])
        );

        // 3. Prisma `@@map("orders")` -> SQL table `orders` edit & Prisma model edit select
        //    bounded TS test subsets, while renamed unbridged SQL table falls back conservatively
        //    and `prisma/migrations/...` falls back with `schema-migration`!
        if Grammar::Sql.is_available() {
            let orders_sql = concat!(
                "CREATE TABLE orders (\n  id INTEGER PRIMARY KEY,\n  total INTEGER NOT NULL\n);\n",
                "CREATE TABLE legacy_entries (\n  id INTEGER PRIMARY KEY,\n  note TEXT NOT NULL\n);\n",
            );
            let prisma_schema = concat!(
                "model Order {\n",
                "  id    Int @id\n",
                "  total Int\n",
                "  @@map(\"orders\")\n",
                "}\n\n",
                "model LegacyEntry {\n",
                "  id   Int @id\n",
                "  note String\n",
                "  @@map(\"legacy_entries\")\n",
                "}\n",
            );
            let (dir_pm, ws_pm) = git_repo(&[
                (
                    "package.json",
                    "{\"name\":\"prisma-map\",\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
                ),
                ("db/schema.sql", orders_sql),
                ("prisma/schema.prisma", prisma_schema),
                (
                    "prisma/migrations/20260101_init/migration.sql",
                    "ALTER TABLE orders ADD COLUMN note TEXT;\n",
                ),
                (
                    "src/orders.ts",
                    concat!(
                        "import { PrismaClient } from '@prisma/client';\n",
                        "export function loadOrder(prisma: PrismaClient, id: number) {\n",
                        "  return prisma.order.findUnique({ where: { id } });\n",
                        "}\n",
                    ),
                ),
                (
                    "src/orders.test.ts",
                    concat!(
                        "import { test, expect } from 'vitest';\n",
                        "import { loadOrder } from './orders';\n",
                        "test('loads order via prisma @@map', () => {\n",
                        "  expect(loadOrder({} as any, 1)).toBeDefined();\n",
                        "});\n",
                    ),
                ),
                (
                    "src/u1.test.ts",
                    "import { test, expect } from 'vitest';\ntest('u1', () => { expect(1).toBe(1); });\n",
                ),
                (
                    "src/u2.test.ts",
                    "import { test, expect } from 'vitest';\ntest('u2', () => { expect(2).toBe(2); });\n",
                ),
            ]);

            // Editing `db/schema.sql` table `orders` traces through Prisma `model Order` (`@@map("orders")`) -> bounded subset.
            fs::write(
                dir_pm.path().join("db/schema.sql"),
                orders_sql.replace("total INTEGER NOT NULL", "total BIGINT NOT NULL"),
            )
            .unwrap();
            let p_pm = plan_for(&ws_pm, Some(&["vitest", "run"]), false);
            assert_eq!(
                p_pm.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_pm.runners[0])
            );
            assert_eq!(
                p_pm.runners[0].steps[0].argv,
                ["vitest", "run", "src/orders.test.ts"]
            );
            fs::write(dir_pm.path().join("db/schema.sql"), orders_sql).unwrap();

            // Editing `prisma/schema.prisma` `model Order` (with `@@map("orders")`) -> bounded subset.
            fs::write(
                dir_pm.path().join("prisma/schema.prisma"),
                prisma_schema.replace("total Int", "total BigInt"),
            )
            .unwrap();
            let p_pm_model = plan_for(&ws_pm, Some(&["vitest", "run"]), false);
            assert_eq!(
                p_pm_model.runners[0].mode,
                Mode::Subset,
                "{:?}",
                reason_lines(&p_pm_model.runners[0])
            );
            assert_eq!(
                p_pm_model.runners[0].steps[0].argv,
                ["vitest", "run", "src/orders.test.ts"]
            );
            fs::write(dir_pm.path().join("prisma/schema.prisma"), prisma_schema).unwrap();

            // Editing unlinked SQL table `legacy_entries` falls back conservatively (`schema-unbounded`).
            fs::write(
                dir_pm.path().join("db/schema.sql"),
                orders_sql.replace("note TEXT NOT NULL", "note VARCHAR(255) NOT NULL"),
            )
            .unwrap();
            let p_pm_unlinked = plan_for(&ws_pm, Some(&["vitest", "run"]), false);
            assert_eq!(p_pm_unlinked.runners[0].mode, Mode::Full);
            assert!(
                p_pm_unlinked.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-unbounded"),
                "{:?}",
                reason_lines(&p_pm_unlinked.runners[0])
            );
            fs::write(dir_pm.path().join("db/schema.sql"), orders_sql).unwrap();

            fs::write(
                dir_pm
                    .path()
                    .join("prisma/migrations/20260101_init/migration.sql"),
                "ALTER TABLE orders ADD COLUMN memo TEXT;\n",
            )
            .unwrap();
            let p_pm_mig = plan_for(&ws_pm, Some(&["vitest", "run"]), false);
            assert_eq!(p_pm_mig.runners[0].mode, Mode::Full);
            assert!(
                p_pm_mig.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-migration"),
                "{:?}",
                reason_lines(&p_pm_mig.runners[0])
            );
        }
    }

    #[test]
    fn ctest_p0_root_paths_dynamic_vars_implicit_deps_extra_args_duplicate_headers_schemas_and_utf8()
     {
        // 1. Root `CMakeLists.txt` (`runner.root == ""`) with subdir using `${CMAKE_SOURCE_DIR}`,
        //    `${PROJECT_SOURCE_DIR}`, `${CMAKE_CURRENT_SOURCE_DIR}`, and `${CMAKE_CURRENT_LIST_DIR}`
        //    MUST resolve without doubling (`app/app/foo.cpp` or `app/src/core.cpp`), AND
        //    `add_test(NAME ... COMMAND driver $<TARGET_FILE:cli>)` + plain target arg MUST link!
        let core_cpp = "int core_fn(int n) { return n + 1; }\n";
        let foo_cpp = "int foo_fn(int n) { return n + 2; }\n";
        let cli_cpp = "int core_fn(int); int main() { return core_fn(1) == 2 ? 0 : 1; }\n";
        let root_cmake = concat!(
            "cmake_minimum_required(VERSION 3.16)\n",
            "project(demo CXX)\n",
            "enable_testing()\n",
            "add_library(other STATIC src/other.cpp)\n",
            "add_executable(other_test tests/other_test.cpp)\n",
            "target_link_libraries(other_test PRIVATE other)\n",
            "add_test(NAME other_test COMMAND other_test)\n",
            "add_executable(extra_test tests/extra_test.cpp)\n",
            "target_link_libraries(extra_test PRIVATE other)\n",
            "add_test(NAME extra_test COMMAND extra_test)\n",
            "add_subdirectory(app)\n",
        );
        let app_cmake = concat!(
            "add_library(core_lib STATIC ${CMAKE_SOURCE_DIR}/src/core.cpp)\n",
            "target_include_directories(core_lib PUBLIC ${PROJECT_SOURCE_DIR}/include)\n",
            "add_library(app_lib STATIC ${CMAKE_CURRENT_SOURCE_DIR}/foo.cpp ${CMAKE_CURRENT_LIST_DIR}/bar.cpp)\n",
            "add_executable(app_test ${CMAKE_CURRENT_SOURCE_DIR}/app_test.cpp)\n",
            "target_link_libraries(app_test PRIVATE app_lib)\n",
            "add_test(NAME app_test COMMAND app_test)\n",
            "add_executable(my_cli ${CMAKE_CURRENT_SOURCE_DIR}/cli.cpp)\n",
            "target_link_libraries(my_cli PRIVATE core_lib)\n",
            "add_executable(driver ${CMAKE_CURRENT_SOURCE_DIR}/driver.cpp)\n",
            "add_test(NAME cli_e2e COMMAND driver $<TARGET_FILE:my_cli> --check)\n",
        );
        let (dir_root, ws_root) = git_repo(&[
            ("CMakeLists.txt", root_cmake),
            ("app/CMakeLists.txt", app_cmake),
            ("include/core.hpp", "int core_fn(int n);\n"),
            ("src/core.cpp", core_cpp),
            ("src/other.cpp", "int other_fn() { return 0; }\n"),
            ("app/foo.cpp", foo_cpp),
            ("app/bar.cpp", "int bar_fn() { return 3; }\n"),
            ("app/app_test.cpp", "int main() { return 0; }\n"),
            ("app/cli.cpp", cli_cpp),
            ("app/driver.cpp", "int main() { return 0; }\n"),
            ("tests/other_test.cpp", "int main() { return 0; }\n"),
            ("tests/extra_test.cpp", "int main() { return 0; }\n"),
        ]);

        // Editing `app/foo.cpp` (registered via `${CMAKE_CURRENT_SOURCE_DIR}/foo.cpp`) selects ONLY `app_test`.
        fs::write(
            dir_root.path().join("app/foo.cpp"),
            foo_cpp.replace("n + 2", "n + 3"),
        )
        .unwrap();
        let p_foo = plan_for(&ws_root, Some(&["ctest"]), false);
        assert_eq!(
            p_foo.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_foo.runners[0])
        );
        assert_eq!(
            p_foo.runners[0].steps[0].argv,
            ["ctest", "-R", "^(app_test)$"]
        );
        fs::write(dir_root.path().join("app/foo.cpp"), foo_cpp).unwrap();

        // Editing `src/core.cpp` (registered in `app/CMakeLists.txt` via `${CMAKE_SOURCE_DIR}/src/core.cpp`
        // and exercised via `add_test(NAME cli_e2e COMMAND driver $<TARGET_FILE:my_cli>)`) selects ONLY `cli_e2e`!
        fs::write(
            dir_root.path().join("src/core.cpp"),
            core_cpp.replace("n + 1", "n + 10"),
        )
        .unwrap();
        let p_core = plan_for(&ws_root, Some(&["ctest"]), false);
        assert_eq!(
            p_core.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_core.runners[0])
        );
        assert_eq!(
            p_core.runners[0].steps[0].argv,
            ["ctest", "-R", "^(cli_e2e)$"]
        );
        fs::write(dir_root.path().join("src/core.cpp"), core_cpp).unwrap();

        // 2. Conditional `list(APPEND ...)`, `CACHE`, `PARENT_SCOPE`, non-`APPEND` `list(...)`,
        //    `link_libraries(...)`, `target_precompile_headers(...)`, unresolvable `$<TARGET_FILE:...>`
        //    and other generator expressions in `add_test` args MUST all fall back with `cmake-dynamic`!
        let cases: &[(&str, &str)] = &[
            (
                "conditional-list-append",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "set(SRCS src/a.cpp)\n",
                    "if(USE_EXTRA)\n  list(APPEND SRCS src/b.cpp)\nendif()\n",
                    "list(APPEND SRCS src/c.cpp)\n",
                    "add_executable(t ${SRCS})\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "cache-set",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "set(SRCS src/a.cpp)\n",
                    "set(SRCS src/b.cpp CACHE STRING \"srcs\")\n",
                    "add_executable(t ${SRCS})\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "non-append-list",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "set(SRCS src/a.cpp src/b.cpp)\n",
                    "list(REMOVE_ITEM SRCS src/b.cpp)\n",
                    "add_executable(t ${SRCS})\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "link-libraries",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "add_library(core STATIC src/a.cpp)\n",
                    "link_libraries(core)\n",
                    "add_executable(t src/b.cpp)\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "target-precompile-headers",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "add_executable(t src/a.cpp)\n",
                    "target_precompile_headers(t PRIVATE src/pch.hpp)\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "add-test-unresolved-target-file",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "add_executable(driver src/a.cpp)\n",
                    "add_test(NAME t COMMAND driver $<TARGET_FILE:missing_cli>)\n",
                ),
            ),
            (
                "add-test-other-genex",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(d CXX)\nenable_testing()\n",
                    "add_executable(driver src/a.cpp)\n",
                    "add_executable(cli src/b.cpp)\n",
                    "add_test(NAME t COMMAND driver $<TARGET_FILE_DIR:cli>/cli)\n",
                ),
            ),
        ];
        for &(label, cmake_body) in cases {
            let (dir_c, ws_c) = git_repo(&[
                ("CMakeLists.txt", cmake_body),
                ("src/a.cpp", "int main() { return 0; }\n"),
                ("src/b.cpp", "int b() { return 1; }\n"),
                ("src/c.cpp", "int c() { return 2; }\n"),
                ("src/pch.hpp", "#pragma once\n"),
            ]);
            fs::write(dir_c.path().join("src/a.cpp"), "int main() { return 1; }\n").unwrap();
            let p = plan_for(&ws_c, Some(&["ctest"]), false);
            assert_eq!(p.runners[0].mode, Mode::Full, "{label}");
            assert!(
                p.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "cmake-dynamic"),
                "{label}: {:?}",
                reason_lines(&p.runners[0])
            );
        }

        // `PARENT_SCOPE` in `sub/CMakeLists.txt` poisons parent variable!
        let (dir_ps, ws_ps) = git_repo(&[
            (
                "CMakeLists.txt",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(ps CXX)\nenable_testing()\n",
                    "set(SRCS src/a.cpp)\n",
                    "add_subdirectory(sub)\n",
                    "add_executable(t ${SRCS})\n",
                    "add_test(NAME t COMMAND t)\n",
                ),
            ),
            (
                "sub/CMakeLists.txt",
                "set(SRCS src/a.cpp src/b.cpp PARENT_SCOPE)\n",
            ),
            ("src/a.cpp", "int main() { return 0; }\n"),
            ("src/b.cpp", "int b() { return 1; }\n"),
        ]);
        fs::write(
            dir_ps.path().join("src/a.cpp"),
            "int main() { return 2; }\n",
        )
        .unwrap();
        let p_ps = plan_for(&ws_ps, Some(&["ctest"]), false);
        assert_eq!(p_ps.runners[0].mode, Mode::Full);
        assert!(
            p_ps.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "cmake-dynamic"),
            "{:?}",
            reason_lines(&p_ps.runners[0])
        );

        // 3. Duplicate-basename headers (`inc_a/config.hpp` and `inc_b/config.hpp`) BOTH record
        //    reverse `#include` edges in `build_include_graph`!
        let (dir_dup, ws_dup) = git_repo(&[
            (
                "CMakeLists.txt",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(dup CXX)\nenable_testing()\n",
                    "add_executable(t_cfg src/use_cfg.cpp)\n",
                    "target_include_directories(t_cfg PRIVATE inc_a inc_b)\n",
                    "add_test(NAME t_cfg COMMAND t_cfg)\n",
                    "add_executable(t_u1 src/u1.cpp)\nadd_test(NAME t_u1 COMMAND t_u1)\n",
                    "add_executable(t_u2 src/u2.cpp)\nadd_test(NAME t_u2 COMMAND t_u2)\n",
                ),
            ),
            ("inc_a/config.hpp", "#define VER_A 1\n"),
            ("inc_b/config.hpp", "#define VER_B 1\n"),
            (
                "src/use_cfg.cpp",
                "#include \"config.hpp\"\nint main() { return 0; }\n",
            ),
            ("src/u1.cpp", "int main() { return 0; }\n"),
            ("src/u2.cpp", "int main() { return 0; }\n"),
        ]);
        fs::write(dir_dup.path().join("inc_b/config.hpp"), "#define VER_B 2\n").unwrap();
        let p_dup = plan_for(&ws_dup, Some(&["ctest"]), false);
        assert_eq!(
            p_dup.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_dup.runners[0])
        );
        assert_eq!(p_dup.runners[0].steps[0].argv, ["ctest", "-R", "^(t_cfg)$"]);

        // 4. Multi-dir `shared_schemas` in `plan_ctest_runner`: CTest under `cpp/` MUST fall back
        //    when top-level `migrations/001.sql` or `spec/openapi.yaml` changes!
        let (dir_sh, ws_sh) = git_repo(&[
            (
                "cpp/CMakeLists.txt",
                concat!(
                    "cmake_minimum_required(VERSION 3.16)\nproject(svc CXX)\nenable_testing()\n",
                    "add_executable(t1 t1.cpp)\nadd_test(NAME t1 COMMAND t1)\n",
                    "add_executable(t2 t2.cpp)\nadd_test(NAME t2 COMMAND t2)\n",
                ),
            ),
            ("cpp/t1.cpp", "int main() { return 0; }\n"),
            ("cpp/t2.cpp", "int main() { return 0; }\n"),
            ("migrations/001.sql", "CREATE TABLE t (id INT);\n"),
            (
                "spec/openapi.yaml",
                "openapi: 3.0.3\ninfo:\n  title: API\n  version: 1.0.0\npaths: {}\n",
            ),
        ]);
        fs::write(
            dir_sh.path().join("migrations/001.sql"),
            "CREATE TABLE t (id BIGINT);\n",
        )
        .unwrap();
        let p_mig = plan_for(&ws_sh, None, false);
        let ctest_mig = p_mig
            .runners
            .iter()
            .find(|r| r.runner == Kind::Ctest)
            .expect("ctest runner");
        assert_eq!(ctest_mig.mode, Mode::Full);
        assert!(
            ctest_mig
                .reasons
                .iter()
                .any(|r| r.code == "schema-migration"),
            "{:?}",
            reason_lines(ctest_mig)
        );
        fs::write(
            dir_sh.path().join("migrations/001.sql"),
            "CREATE TABLE t (id INT);\n",
        )
        .unwrap();

        fs::write(
            dir_sh.path().join("spec/openapi.yaml"),
            "openapi: 3.0.3\ninfo:\n  title: API\n  version: 2.0.0\npaths: {}\n",
        )
        .unwrap();
        let p_spec = plan_for(&ws_sh, None, false);
        let ctest_spec = p_spec
            .runners
            .iter()
            .find(|r| r.runner == Kind::Ctest)
            .expect("ctest runner");
        assert_eq!(ctest_spec.mode, Mode::Full);
        assert!(
            ctest_spec
                .reasons
                .iter()
                .any(|r| r.code == "schema-unbounded"),
            "{:?}",
            reason_lines(ctest_spec)
        );

        // 5. UTF-8 backslash escapes `\é` in `parse_cmake_commands` (quoted & unquoted) and
        //    `strip_c_like_line_comments_keep_strings` MUST never panic!
        let parsed = parse_cmake_commands("message(\"\\é\")\nset(GREETING \\é)\n").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].args, ["é"]);
        assert_eq!(parsed[1].args, ["GREETING", "é"]);
        let mut blk = false;
        let stripped =
            strip_c_like_line_comments_keep_strings("const char* s = \"\\é\"; // c", &mut blk);
        assert!(stripped.contains("\\é"), "{stripped}");
    }

    #[test]
    fn sbt_p0_implicits_comma_relative_imports_supertypes_concrete_fallback_and_project_scala_facts()
     {
        if !Grammar::Scala.is_available() {
            return;
        }
        let implicits_scala = concat!(
            "package com.acme.syntax\n",
            "object Implicits {\n",
            "  implicit class RichMoney(val n: Int) extends AnyVal {\n",
            "    def doubled: Int = n * 2\n",
            "  }\n",
            "}\n",
        );
        let rate_scala =
            "package com.acme.shipping\nobject Rate {\n  def cost(n: Int): Int = n + 5\n}\n";
        let tax_scala =
            "package com.acme.billing\nobject Tax {\n  def vat(n: Int): Int = n / 5\n}\n";

        let (dir, ws) = git_repo(&[
            ("build.sbt", "name := \"shop\"\nscalaVersion := \"3.4.2\"\n"),
            (
                "src/main/scala/com/acme/syntax/Implicits.scala",
                implicits_scala,
            ),
            ("src/main/scala/com/acme/shipping/Rate.scala", rate_scala),
            ("src/main/scala/com/acme/billing/Tax.scala", tax_scala),
            // 1. Wildcard object import `import com.acme.syntax.Implicits._` + non-suffix `AnyFlatSpec`!
            (
                "src/test/scala/com/acme/web/BillingVerify.scala",
                concat!(
                    "package com.acme.web\n",
                    "import com.acme.syntax.Implicits._\n",
                    "class BillingVerify extends AnyFlatSpec {\n",
                    "  \"money\" should \"double\" in {\n",
                    "    assert(5.doubled == 10)\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            // 2. Comma-separated import `import com.acme.billing.Tax, com.acme.shipping.Rate` + ZIO object!
            (
                "src/test/scala/com/acme/web/ShippingChecks.scala",
                concat!(
                    "package com.acme.web\n",
                    "import com.acme.billing.Tax, com.acme.shipping.Rate\n",
                    "object ShippingChecks extends ZIOSpecDefault {\n",
                    "  val c = Rate.cost(1) + Tax.vat(10)\n",
                    "}\n",
                ),
            ),
            // 3. Relative package import `package com.acme; import billing.Tax`!
            (
                "src/test/scala/com/acme/RelativeBillingSpec.scala",
                concat!(
                    "package com.acme\n",
                    "import billing.Tax\n",
                    "class RelativeBillingSpec extends AnyFunSuite {\n",
                    "  test(\"relative import\") { assert(Tax.vat(10) == 2) }\n",
                    "}\n",
                ),
            ),
            // Unrelated suites to keep subset below TOO_BROAD_PERCENT.
            (
                "src/test/scala/com/acme/U1Spec.scala",
                "package com.acme\nclass U1Spec { test(\"u1\") { assert(true) } }\n",
            ),
            (
                "src/test/scala/com/acme/U2Spec.scala",
                "package com.acme\nclass U2Spec { test(\"u2\") { assert(true) } }\n",
            ),
            (
                "src/test/scala/com/acme/U3Spec.scala",
                "package com.acme\nclass U3Spec { test(\"u3\") { assert(true) } }\n",
            ),
            (
                "src/test/scala/com/acme/U4Spec.scala",
                "package com.acme\nclass U4Spec { test(\"u4\") { assert(true) } }\n",
            ),
        ]);

        // Editing `Implicits.scala` selects `com.acme.web.BillingVerify` (AnyFlatSpec, non-suffix!)
        // even though `BillingVerify` never mentions `Implicits` in its body!
        fs::write(
            dir.path()
                .join("src/main/scala/com/acme/syntax/Implicits.scala"),
            implicits_scala.replace("n * 2", "n * 3"),
        )
        .unwrap();
        let p_imp = plan_for(&ws, Some(&["sbt", "test"]), false);
        assert_eq!(
            p_imp.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_imp.runners[0])
        );
        assert_eq!(
            p_imp.runners[0].steps[0].argv,
            ["sbt", "testOnly com.acme.web.BillingVerify"]
        );
        fs::write(
            dir.path()
                .join("src/main/scala/com/acme/syntax/Implicits.scala"),
            implicits_scala,
        )
        .unwrap();

        // Editing `Rate.scala` selects `com.acme.web.ShippingChecks` (comma import + ZIOSpecDefault!).
        fs::write(
            dir.path()
                .join("src/main/scala/com/acme/shipping/Rate.scala"),
            rate_scala.replace("n + 5", "n + 6"),
        )
        .unwrap();
        let p_rate = plan_for(&ws, Some(&["sbt", "test"]), false);
        assert_eq!(
            p_rate.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_rate.runners[0])
        );
        assert_eq!(
            p_rate.runners[0].steps[0].argv,
            ["sbt", "testOnly com.acme.web.ShippingChecks"]
        );
        fs::write(
            dir.path()
                .join("src/main/scala/com/acme/shipping/Rate.scala"),
            rate_scala,
        )
        .unwrap();

        // Editing `Tax.scala` selects BOTH `RelativeBillingSpec` (relative `import billing.Tax`)
        // AND `ShippingChecks` (comma import)!
        fs::write(
            dir.path().join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala.replace("n / 5", "n / 4"),
        )
        .unwrap();
        let p_tax = plan_for(&ws, Some(&["sbt", "test"]), false);
        assert_eq!(
            p_tax.runners[0].mode,
            Mode::Subset,
            "{:?}",
            reason_lines(&p_tax.runners[0])
        );
        let cmd = &p_tax.runners[0].steps[0].argv[1];
        assert!(
            cmd.contains("com.acme.RelativeBillingSpec")
                && cmd.contains("com.acme.web.ShippingChecks"),
            "{cmd}"
        );
        fs::write(
            dir.path().join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala,
        )
        .unwrap();

        // Reached concrete test file under `src/test/` with unrecognized custom base (`!collects()`)
        // alongside a collecting `TaxSpec` MUST fall back to `Mode::Full` rather than silently drop it!
        let (dir_cc, ws_cc) = git_repo(&[
            ("build.sbt", "name := \"shop\"\nscalaVersion := \"3.4.2\"\n"),
            ("src/main/scala/com/acme/billing/Tax.scala", tax_scala),
            (
                "src/test/scala/com/acme/billing/TaxSpec.scala",
                "package com.acme.billing\nclass TaxSpec { test(\"vat\") { assert(Tax.vat(10) == 2) } }\n",
            ),
            (
                "src/test/scala/com/acme/billing/BillingVerify.scala",
                "package com.acme.billing\nclass BillingVerify extends CustomCompanyBase {\n  val x = Tax.vat(10)\n}\n",
            ),
            (
                "src/test/scala/com/acme/billing/U1Spec.scala",
                "package com.acme.billing\nclass U1Spec { test(\"u1\") { assert(true) } }\n",
            ),
            (
                "src/test/scala/com/acme/billing/U2Spec.scala",
                "package com.acme.billing\nclass U2Spec { test(\"u2\") { assert(true) } }\n",
            ),
        ]);
        fs::write(
            dir_cc
                .path()
                .join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala.replace("n / 5", "n / 4"),
        )
        .unwrap();
        let p_cc = plan_for(&ws_cc, Some(&["sbt", "test"]), false);
        assert_eq!(p_cc.runners[0].mode, Mode::Full);
        assert!(
            p_cc.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "ambiguous-filter"),
            "{:?}",
            reason_lines(&p_cc.runners[0])
        );

        // `project/Build.scala` with `Tests.Filter` forces `test-config` full fallback!
        let (dir_ps, ws_ps) = git_repo(&[
            ("build.sbt", "name := \"shop\"\nscalaVersion := \"3.4.2\"\n"),
            (
                "project/Build.scala",
                "object Build { val f = Tests.Filter(_.endsWith(\"Fast\")) }\n",
            ),
            ("src/main/scala/com/acme/billing/Tax.scala", tax_scala),
            (
                "src/test/scala/com/acme/billing/TaxSpec.scala",
                "package com.acme.billing\nclass TaxSpec { test(\"vat\") { assert(Tax.vat(10) == 2) } }\n",
            ),
            (
                "src/test/scala/com/acme/billing/U1Spec.scala",
                "package com.acme.billing\nclass U1Spec { test(\"u1\") { assert(true) } }\n",
            ),
        ]);
        fs::write(
            dir_ps
                .path()
                .join("src/main/scala/com/acme/billing/Tax.scala"),
            tax_scala.replace("n / 5", "n / 4"),
        )
        .unwrap();
        let p_ps = plan_for(&ws_ps, Some(&["sbt", "test"]), false);
        assert_eq!(p_ps.runners[0].mode, Mode::Full);
        assert!(
            p_ps.runners[0]
                .reasons
                .iter()
                .any(|r| r.code == "test-config"),
            "{:?}",
            reason_lines(&p_ps.runners[0])
        );
    }

    #[test]
    fn cross_runner_shared_schemas_migrations_runtime_read_and_prisma_codegen_fallbacks() {
        // 1. Multi-runner workspace (root `pytest` at `""` + subdir `cargo` at `"backend"`):
        //    editing `migrations/001.sql` MUST force `schema-migration` fallback on BOTH runners,
        //    even though root `pytest` contains `migrations/001.sql`!
        if Grammar::Sql.is_available() && Grammar::Python.is_available() {
            let (dir_mr, ws_mr) = git_repo(&[
                ("migrations/001.sql", "CREATE TABLE orders (id INT);\n"),
                ("test_root.py", "def test_root():\n    assert 1 == 1\n"),
                (
                    "backend/Cargo.toml",
                    "[package]\nname = \"svc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "backend/src/lib.rs",
                    "#[test] fn t_backend() { assert_eq!(1, 1); }\n",
                ),
                (
                    "backend/spec/openapi.yaml",
                    "openapi: 3.0.3\ninfo:\n  title: Svc\n  version: 1.0.0\npaths: {}\n",
                ),
                (
                    "web/package.json",
                    "{\"name\":\"web\",\"scripts\":{\"test\":\"node --test\"}}\n",
                ),
                (
                    "web/src/contract.test.js",
                    "const fs = require('fs');\nconst test = require('node:test');\ntest('spec', () => { fs.readFileSync('../backend/spec/openapi.yaml', 'utf8'); });\n",
                ),
                (
                    "web/src/u1.test.js",
                    "const test = require('node:test');\ntest('u1', () => {});\n",
                ),
            ]);

            fs::write(
                dir_mr.path().join("migrations/001.sql"),
                "CREATE TABLE orders (id BIGINT);\n",
            )
            .unwrap();
            let p_mig = plan_for(&ws_mr, None, false);
            assert!(
                p_mig.runners.len() >= 2,
                "expected multi-runner plan, got {:?}",
                p_mig
                    .runners
                    .iter()
                    .map(|r| (r.runner, &r.root))
                    .collect::<Vec<_>>()
            );
            for r in &p_mig.runners {
                assert_eq!(
                    r.mode,
                    Mode::Full,
                    "runner {:?} at {:?} missed migrations/001.sql: {:?}",
                    r.runner,
                    r.root,
                    reason_lines(r)
                );
                assert!(
                    r.reasons.iter().any(|rs| rs.code == "schema-migration"),
                    "runner {:?} at {:?}: {:?}",
                    r.runner,
                    r.root,
                    reason_lines(r)
                );
            }
            fs::write(
                dir_mr.path().join("migrations/001.sql"),
                "CREATE TABLE orders (id INT);\n",
            )
            .unwrap();

            // Cross-runner runtime read: `backend/spec/openapi.yaml` is inside `backend/`'s root,
            // yet `web/src/contract.test.js` reads it dynamically -> `web` MUST fall back with
            // `schema-runtime-load`!
            if Grammar::JavaScript.is_available() {
                fs::write(
                    dir_mr.path().join("backend/spec/openapi.yaml"),
                    "openapi: 3.0.3\ninfo:\n  title: Svc\n  version: 2.0.0\npaths: {}\n",
                )
                .unwrap();
                let p_rt = plan_for(&ws_mr, None, false);
                let web_plan = p_rt
                    .runners
                    .iter()
                    .find(|r| r.root == "web")
                    .expect("web runner");
                assert_eq!(web_plan.mode, Mode::Full, "{:?}", reason_lines(web_plan));
                assert!(
                    web_plan
                        .reasons
                        .iter()
                        .any(|r| r.code == "schema-runtime-load"),
                    "{:?}",
                    reason_lines(web_plan)
                );
            }
        }

        // 2. Prisma codegen active via `generator client { ... }` in `schema.prisma` OR
        //    `@prisma/client` / `prisma` in `package.json` MUST fall back with `schema-codegen`!
        if Grammar::TypeScript.is_available() {
            let prisma_with_gen = concat!(
                "generator client {\n",
                "  provider = \"prisma-client-js\"\n",
                "}\n\n",
                "model Order {\n",
                "  id    Int @id\n",
                "  total Int\n",
                "}\n",
            );
            let (dir_pg, ws_pg) = git_repo(&[
                (
                    "package.json",
                    "{\"name\":\"prisma-gen\",\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
                ),
                ("prisma/schema.prisma", prisma_with_gen),
                (
                    "src/orders.ts",
                    "import { PrismaClient } from '@prisma/client';\nexport function load(p: PrismaClient, id: number) { return p.order.findUnique({ where: { id } }); }\n",
                ),
                (
                    "src/orders.test.ts",
                    "import { test } from 'vitest';\nimport { load } from './orders';\ntest('load', () => { load({} as any, 1); });\n",
                ),
                (
                    "src/u1.test.ts",
                    "import { test } from 'vitest';\ntest('u1', () => {});\n",
                ),
                (
                    "src/u2.test.ts",
                    "import { test } from 'vitest';\ntest('u2', () => {});\n",
                ),
            ]);
            fs::write(
                dir_pg.path().join("prisma/schema.prisma"),
                prisma_with_gen.replace("total Int", "total BigInt"),
            )
            .unwrap();
            let p_gen = plan_for(&ws_pg, Some(&["vitest", "run"]), false);
            assert_eq!(p_gen.runners[0].mode, Mode::Full);
            assert!(
                p_gen.runners[0]
                    .reasons
                    .iter()
                    .any(|r| r.code == "schema-codegen" && r.message.contains("schema.prisma")),
                "{:?}",
                reason_lines(&p_gen.runners[0])
            );

            // Prisma codegen active via `@prisma/client` or `prisma` in `package.json` (no generator block).
            let prisma_no_gen = "model Order {\n  id    Int @id\n  total Int\n}\n";
            for pkg_json in [
                "{\"name\":\"p\",\"dependencies\":{\"@prisma/client\":\"^6.0.0\"},\"devDependencies\":{\"vitest\":\"^2.0.0\"}}\n",
                "{\"name\":\"p\",\"devDependencies\":{\"prisma\":\"^6.0.0\",\"vitest\":\"^2.0.0\"}}\n",
            ] {
                let (dir_pp, ws_pp) = git_repo(&[
                    ("package.json", pkg_json),
                    ("prisma/schema.prisma", prisma_no_gen),
                    (
                        "src/orders.ts",
                        "import { PrismaClient } from '@prisma/client';\nexport function load(p: PrismaClient, id: number) { return p.order.findUnique({ where: { id } }); }\n",
                    ),
                    (
                        "src/orders.test.ts",
                        "import { test } from 'vitest';\nimport { load } from './orders';\ntest('load', () => { load({} as any, 1); });\n",
                    ),
                    (
                        "src/u1.test.ts",
                        "import { test } from 'vitest';\ntest('u1', () => {});\n",
                    ),
                    (
                        "src/u2.test.ts",
                        "import { test } from 'vitest';\ntest('u2', () => {});\n",
                    ),
                ]);
                fs::write(
                    dir_pp.path().join("prisma/schema.prisma"),
                    prisma_no_gen.replace("total Int", "total BigInt"),
                )
                .unwrap();
                let p_pkg = plan_for(&ws_pp, Some(&["vitest", "run"]), false);
                assert_eq!(p_pkg.runners[0].mode, Mode::Full, "{pkg_json}");
                assert!(
                    p_pkg.runners[0]
                        .reasons
                        .iter()
                        .any(|r| r.code == "schema-codegen" && r.message.contains("package.json")),
                    "{pkg_json}: {:?}",
                    reason_lines(&p_pkg.runners[0])
                );
            }
        }
    }
}
