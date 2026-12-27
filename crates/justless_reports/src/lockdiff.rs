//! Dependency changes in lockfile patches (`Cargo.lock`, `package-lock.json`,
//! `npm-shrinkwrap.json`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lock`, `uv.lock`,
//! `go.sum`, `go.work.sum`, `poetry.lock`, `Gemfile.lock`, `composer.lock`,
//! `flake.lock`, `Package.resolved`, `mix.lock`, `pubspec.lock`,
//! `gradle.lockfile`, `Podfile.lock`, `packages.lock.json`, `Pipfile.lock`,
//! `deno.lock`, `pdm.lock`, `pixi.lock`, `.terraform.lock.hcl`, `conan.lock`,
//! and `renv.lock`) plus generated/snapshot file folding.
//!
//! A lockfile hunk says where lines changed, not which packages did. For each
//! supported lockfile section of a `git diff`, `git show`, `git log -p`,
//! `gh pr diff`, or `glab mr diff`, both revisions are read by the blob ids on
//! its `index OLD..NEW` line when present locally, falling back to hunk-based
//! parsing when remote blobs are absent. The section is described as packages
//! added, removed and updated and dependency links changed. A `source` or
//! `checksum` that changed on a version present in both revisions, or a source
//! added to or removed from such a version, is flagged on its own line, since
//! that is how a substituted package looks.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::summary::Summary;
use justless_core::view_util::{short_slice, strip_ansi_cow};

/// The largest patch this module reads.
pub const LIMIT: u64 = 8 * 1024 * 1024;

/// Minimum patch section length (in lines) before a generated/snapshot file is folded.
pub const GENERATED_FOLD_LINES: usize = 25;

/// Minimum changed (`+` plus `-`) lines before a `.svg` file is folded as a
/// large generated/exported graphic; small hand-edited SVGs stay inline.
pub const SVG_FOLD_CHANGED_LINES: usize = 100;

/// One lockfile or folded generated section of a patch.
pub struct Section {
    /// The file as the patch names it, such as `Cargo.lock` or `tool/Cargo.lock`.
    pub path: String,
    /// The section's first and last stdout lines, from `diff --git` / `diff --cc` on.
    pub first: usize,
    pub last: usize,
    /// The line that names the file, what changed and its lines.
    head: String,
    /// A source or checksum that changed on an existing version, each a line.
    pub flags: Vec<String>,
    /// Indented lists of the packages and links that changed.
    body: String,
    /// True for folded generated/snapshot files whose `head` replaces the section header.
    generated: bool,
}

impl Section {
    /// The description, flags first so they stay when the rest is clipped.
    pub fn text(&self) -> String {
        let flags_len: usize = self.flags.iter().map(|f| f.len() + 5).sum();
        let mut text = String::with_capacity(self.head.len() + flags_len + self.body.len());
        text.push_str(&self.head);
        for flag in &self.flags {
            text.push_str("  ! ");
            text.push_str(flag);
            text.push('\n');
        }
        text.push_str(&self.body);
        text
    }
}

/// Whether a `git` in `words` names another repository with an option before its
/// subcommand: `-C DIR`, `--git-dir` or `--work-tree`. After the subcommand, `-C`
/// is `git diff`'s copy detection.
fn names_other_repository(words: &[&str]) -> bool {
    let mut rest = words;
    while let Some(position) = rest.iter().position(|word| {
        Path::new(word)
            .file_name()
            .is_some_and(|name| name == "git")
    }) {
        let mut options = &rest[position + 1..];
        while let Some((first, tail)) = options.split_first() {
            if first.starts_with("-C")
                || first.starts_with("--git-dir")
                || first.starts_with("--work-tree")
            {
                return true;
            }
            if !first.starts_with('-') {
                break;
            }
            options = match *first {
                "-c" | "--namespace" | "--config-env" => tail.get(1..).unwrap_or_default(),
                _ => tail,
            };
        }
        rest = options;
    }
    false
}

/// Whether `words` run `git diff`, `git show`, `git log -p`, `gh pr diff` or
/// `glab mr diff`, whose output may hold a patch, and do not print a file's
/// content, as `git show REV:PATH` does.
pub fn applies(words: &[&str]) -> bool {
    if justless_views::floor::prints_file(words) {
        return false;
    }
    let raw_words = words;
    let owned = justless_shell::wrappers::effective(words);
    let words: Vec<&str> = match &owned {
        Some(words) => words.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let Some((program, mut rest)) = words.split_first() else {
        return false;
    };
    let Some(name) = Path::new(program).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    match name {
        "gh" => matches!(rest, ["pr", "diff", ..]),
        "glab" => matches!(rest, ["mr", "diff", ..]),
        "git" => {
            // Options such as `-C DIR` or `--git-dir` read another repository, where
            // these blob ids would not resolve, and wrappers drop them.
            if names_other_repository(raw_words) {
                return false;
            }
            while let Some((first, tail)) = rest.split_first() {
                let stripped = justless_shell::filters::git_display_subcommand(rest);
                if stripped.len() != rest.len() {
                    rest = stripped;
                    continue;
                }
                match *first {
                    "-p" | "--paginate" => rest = tail,
                    "-c" if !tail.is_empty() => rest = &tail[1..],
                    _ => break,
                }
            }
            match rest.split_first() {
                Some((&("diff" | "show"), _)) => true,
                Some((&"log", args)) => args.iter().take_while(|w| **w != "--").any(|w| {
                    matches!(*w, "-p" | "-u" | "--patch")
                        || w.starts_with("-U")
                        || w.starts_with("--unified=")
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockFormat {
    Cargo,
    Npm,
    Yarn,
    Pnpm,
    Bun,
    Uv,
    GoSum,
    Poetry,
    Gemfile,
    Composer,
    Flake,
    SwiftResolved,
    Mix,
    Pubspec,
    Gradle,
    Podfile,
    NuGet,
    Pipfile,
    Deno,
    Pdm,
    Pixi,
    Terraform,
    Conan,
    Renv,
}

impl LockFormat {
    fn of_path(path: &str) -> Option<Self> {
        match Path::new(path).file_name().and_then(|n| n.to_str())? {
            "Cargo.lock" => Some(Self::Cargo),
            "package-lock.json" | "npm-shrinkwrap.json" => Some(Self::Npm),
            "yarn.lock" => Some(Self::Yarn),
            "pnpm-lock.yaml" => Some(Self::Pnpm),
            "bun.lock" => Some(Self::Bun),
            "uv.lock" => Some(Self::Uv),
            "go.sum" | "go.work.sum" => Some(Self::GoSum),
            "poetry.lock" => Some(Self::Poetry),
            "Gemfile.lock" => Some(Self::Gemfile),
            "composer.lock" => Some(Self::Composer),
            "flake.lock" => Some(Self::Flake),
            "Package.resolved" => Some(Self::SwiftResolved),
            "mix.lock" => Some(Self::Mix),
            "pubspec.lock" => Some(Self::Pubspec),
            "Podfile.lock" => Some(Self::Podfile),
            "packages.lock.json" => Some(Self::NuGet),
            "Pipfile.lock" => Some(Self::Pipfile),
            "deno.lock" => Some(Self::Deno),
            "pdm.lock" => Some(Self::Pdm),
            "pixi.lock" => Some(Self::Pixi),
            ".terraform.lock.hcl" => Some(Self::Terraform),
            "conan.lock" => Some(Self::Conan),
            "renv.lock" => Some(Self::Renv),
            name if name == "gradle.lockfile" || name.ends_with("-gradle.lockfile") => {
                Some(Self::Gradle)
            }
            _ => None,
        }
    }
}

/// Whether `path` names a lockfile with a dedicated dependency-diff parser.
pub fn is_lockfile_path(path: &str) -> bool {
    LockFormat::of_path(path).is_some()
}

/// Whether `path` is a generated artifact or snapshot whose large diff sections
/// fold to a single summary line.
pub fn is_generated_path(path: &str) -> bool {
    let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.contains(".generated.")
        || [
            ".snap",
            ".snap.new",
            ".min.js",
            ".min.css",
            ".pb.go",
            ".pb.rs",
            ".pb.ts",
            ".pb.js",
            ".pb.cc",
            ".pb.h",
            "_pb2.py",
            "_pb2_grpc.py",
            "_pb2.pyi",
            ".gen.go",
            ".gen.ts",
            ".gen.rs",
            ".graphql.ts",
            ".d.ts.map",
            ".js.map",
            ".css.map",
            ".g.dart",
            ".freezed.dart",
            ".Designer.cs",
            ".g.cs",
            ".g.i.cs",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}

/// Whether `path` names an SVG file, which only folds when its diff changes
/// more than [`SVG_FOLD_CHANGED_LINES`] lines.
pub fn is_svg_path(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".svg") || name.ends_with(".SVG"))
}

/// The path a `diff --git`, `diff --cc` or `diff --combined` line names, unquoted.
fn diff_section_path(line: &str) -> Option<String> {
    if !line.starts_with("diff --") {
        return None;
    }
    if let Some(names) = line.strip_prefix("diff --git ") {
        justless_core::git_paths::diff_git_paths(line)
            .map(|(_, new)| new)
            .filter(|new| justless_core::git_paths::printable(new))
            .or_else(|| {
                names
                    .rsplit_once(" b/")
                    .map(|(_, path)| path)
                    .filter(|path| !path.starts_with('"'))
                    .map(str::to_owned)
            })
    } else if let Some(path) = line
        .strip_prefix("diff --cc ")
        .or_else(|| line.strip_prefix("diff --combined "))
    {
        let path = path.trim();
        Some(justless_core::git_paths::git_header_path(path))
            .filter(|path| !path.is_empty() && justless_core::git_paths::printable(path))
    } else {
        None
    }
}

fn combined_parents(line: &str) -> Option<usize> {
    if !line.starts_with("@@@") {
        return None;
    }
    let at = line.bytes().take_while(|&b| b == b'@').count();
    let rest = line.get(at..)?;
    if !rest.starts_with(" -") {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut i = 2;
    while i + at < bytes.len() {
        if bytes[i] == b' ' && bytes[i + 1..i + 1 + at].iter().all(|&b| b == b'@') {
            return Some(at - 1);
        }
        i += 1;
    }
    None
}

fn is_hunk_line(line: &str) -> bool {
    line.starts_with("@@ ") || combined_parents(line).is_some()
}

enum ActiveKind<'a> {
    Lock {
        format: LockFormat,
        blobs: Option<String>,
        new_file: bool,
        deleted_file: bool,
        /// A rename, copy or mode change, which a package summary would leave out.
        moved: bool,
        hunk_lines: Vec<&'a str>,
    },
    Generated {
        added: usize,
        deleted: usize,
        parents: usize,
        svg: bool,
    },
}

struct ActiveSection<'a> {
    path: String,
    first: usize,
    last: usize,
    hunks: bool,
    kind: ActiveKind<'a>,
}

/// Describe each supported lockfile section of `patch` (from local git blobs or
/// remote hunks) and fold large generated/snapshot file sections. Line numbers
/// start at 1, as in `justless log`.
#[cfg(test)]
fn sections(patch: &str, cwd: &Path) -> Vec<Section> {
    sections_with_redactor(patch, cwd, None)
}

/// Describe each supported lockfile section of `patch` (from local git blobs or
/// remote hunks) and fold large generated/snapshot file sections, redacting
/// secrets in `patch` and in locally resolved lockfile blobs before parsing,
/// short-slicing revisions, or formatting flags. Line numbers start at 1.
pub fn sections_with_redactor(
    patch: &str,
    cwd: &Path,
    redactor: Option<&justless_core::redact::Redactor>,
) -> Vec<Section> {
    let clean = strip_ansi_cow(patch);
    let redacted = match redactor {
        Some(r) => r.text(clean.as_ref()),
        None => Cow::Borrowed(clean.as_ref()),
    };
    let patch = redacted.as_ref();
    if !patch.contains("diff --") {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut current: Option<ActiveSection<'_>> = None;
    let finish = |section: Option<ActiveSection<'_>>, found: &mut Vec<Section>| {
        let Some(section) = section else {
            return;
        };
        match section.kind {
            ActiveKind::Lock {
                format,
                blobs,
                new_file,
                deleted_file,
                moved,
                hunk_lines,
            } => {
                if moved {
                    return;
                }
                let described = match blobs.as_deref().map(|ids| {
                    describe(
                        &section.path,
                        format,
                        section.first,
                        section.last,
                        ids,
                        cwd,
                        redactor,
                    )
                }) {
                    Some(DescribeOutcome::Described(sec)) => Some(sec),
                    // Both blobs were read locally and the full-file parser explicitly
                    // failed closed (e.g. conflicting duplicate checksums): NEVER fall
                    // back to hunk parsing.
                    Some(DescribeOutcome::FailedClosed) => None,
                    Some(DescribeOutcome::MissingBlob) | None => describe_from_hunks(
                        &section.path,
                        format,
                        section.first,
                        section.last,
                        new_file,
                        deleted_file,
                        &hunk_lines,
                    ),
                };
                if let Some(sec) = described {
                    found.push(sec);
                }
            }
            ActiveKind::Generated {
                added,
                deleted,
                svg,
                ..
            } => {
                let should_fold = if svg {
                    added + deleted > SVG_FOLD_CHANGED_LINES
                } else {
                    section.last.saturating_sub(section.first) + 1 > GENERATED_FOLD_LINES
                };
                if should_fold {
                    let head = format!(
                        "=== {} (generated, +{added} -{deleted}) [stdout:{}-{}]\n",
                        section.path, section.first, section.last
                    );
                    found.push(Section {
                        path: section.path,
                        first: section.first,
                        last: section.last,
                        head,
                        flags: Vec::new(),
                        body: String::new(),
                        generated: true,
                    });
                }
            }
        }
    };
    for (index, line) in patch.lines().enumerate() {
        let number = index + 1;
        if line.starts_with("diff --") && diff_section_path(line).is_none() {
            // A file this module cannot name, such as a quoted path, still ends
            // the section before it.
            finish(current.take(), &mut found);
            continue;
        }
        if let Some(path) = diff_section_path(line) {
            finish(current.take(), &mut found);
            current = if let Some(format) = LockFormat::of_path(&path) {
                Some(ActiveSection {
                    path: path.clone(),
                    first: number,
                    last: number,
                    hunks: false,
                    kind: ActiveKind::Lock {
                        format,
                        blobs: None,
                        new_file: false,
                        deleted_file: false,
                        moved: false,
                        hunk_lines: Vec::new(),
                    },
                })
            } else if is_generated_path(&path) || is_svg_path(&path) {
                Some(ActiveSection {
                    path: path.clone(),
                    first: number,
                    last: number,
                    hunks: false,
                    kind: ActiveKind::Generated {
                        added: 0,
                        deleted: 0,
                        parents: 0,
                        svg: !is_generated_path(&path),
                    },
                })
            } else {
                None
            };
            continue;
        }
        let Some(active) = current.as_mut() else {
            continue;
        };
        let part = if active.hunks {
            line.starts_with([' ', '+', '-', '\\']) || is_hunk_line(line)
        } else if is_hunk_line(line) {
            active.hunks = true;
            true
        } else {
            if let ActiveKind::Lock {
                blobs,
                new_file,
                deleted_file,
                moved,
                ..
            } = &mut active.kind
            {
                if ["rename from ", "copy from ", "old mode "]
                    .iter()
                    .any(|p| line.starts_with(p))
                {
                    *moved = true;
                } else if let Some(ids) = line.strip_prefix("index ") {
                    *blobs = Some(ids.split(' ').next().unwrap_or_default().to_owned());
                } else if line == "--- /dev/null" {
                    *new_file = true;
                } else if line == "+++ /dev/null" {
                    *deleted_file = true;
                }
            }
            !line.is_empty() && !line.starts_with("commit ")
        };
        if part {
            active.last = number;
            if active.hunks {
                match &mut active.kind {
                    ActiveKind::Lock { hunk_lines, .. } => {
                        hunk_lines.push(line);
                    }
                    ActiveKind::Generated {
                        added,
                        deleted,
                        parents,
                        ..
                    } => {
                        if let Some(p) = combined_parents(line) {
                            *parents = p;
                        } else if line.starts_with("@@ ") {
                            *parents = 0;
                        } else if *parents >= 2 {
                            let prefix = line.as_bytes().get(..*parents).unwrap_or(&[]);
                            if prefix.contains(&b'+') {
                                *added += 1;
                            } else if prefix.contains(&b'-') {
                                *deleted += 1;
                            }
                        } else if line.starts_with('+') {
                            *added += 1;
                        } else if line.starts_with('-') {
                            *deleted += 1;
                        }
                    }
                }
            }
        } else {
            finish(current.take(), &mut found);
        }
    }
    finish(current, &mut found);
    found
}

fn section_from_changes(path: &str, first: usize, last: usize, changes: Changes) -> Section {
    let (head, body) = changes.render(path, first, last);
    Section {
        path: path.to_owned(),
        first,
        last,
        head,
        flags: changes.flags,
        body,
        generated: false,
    }
}

fn collect_prefixed(hunk_lines: &[&str], prefix: char) -> String {
    let mut out = String::new();
    for &line in hunk_lines {
        if let Some(rest) = line.strip_prefix(prefix) {
            out.push_str(rest);
            out.push('\n');
        }
    }
    out
}

enum DescribeOutcome {
    Described(Section),
    MissingBlob,
    FailedClosed,
}

fn describe(
    path: &str,
    format: LockFormat,
    first: usize,
    last: usize,
    ids: &str,
    cwd: &Path,
    redactor: Option<&justless_core::redact::Redactor>,
) -> DescribeOutcome {
    let Some((old, new)) = ids.split_once("..") else {
        return DescribeOutcome::MissingBlob;
    };
    let Some(old) = revision(old, None, cwd) else {
        return DescribeOutcome::MissingBlob;
    };
    let Some(new) = revision(new, Some(path), cwd) else {
        return DescribeOutcome::MissingBlob;
    };
    let (old, new) = match redactor {
        Some(r) => (r.text(&old), r.text(&new)),
        None => (Cow::Borrowed(old.as_str()), Cow::Borrowed(new.as_str())),
    };
    // A summary lists package changes only, so a change elsewhere in the file
    // shows the raw diff instead.
    if unmodeled_changed(format, old.as_ref(), new.as_ref()) != Some(false) {
        return DescribeOutcome::FailedClosed;
    }
    match compare_format(format, old.as_ref(), new.as_ref()) {
        // Revisions that differ with no package change to name changed elsewhere.
        Some(changes) if changes.is_empty() && old != new => DescribeOutcome::FailedClosed,
        Some(changes) => {
            DescribeOutcome::Described(section_from_changes(path, first, last, changes))
        }
        None => DescribeOutcome::FailedClosed,
    }
}

/// What a lockfile records outside the package model a summary compares:
/// `fixed` must match between revisions, and `entries` must match for each
/// entry identity both revisions hold.
#[derive(Default)]
struct Unmodeled {
    fixed: BTreeMap<String, serde_json::Value>,
    entries: BTreeMap<String, serde_json::Value>,
}

/// Whether two full revisions of a lockfile differ outside the package model,
/// or `None` when either does not parse. A lockfile added or deleted whole is
/// only checked for a Yarn header that names two packages.
fn unmodeled_changed(format: LockFormat, old: &str, new: &str) -> Option<bool> {
    if old.is_empty() || new.is_empty() {
        return match format {
            LockFormat::Yarn => yarn_ranges(if old.is_empty() { new } else { old }).map(|_| false),
            _ => Some(false),
        };
    }
    let read = match format {
        LockFormat::Cargo => cargo_unmodeled,
        LockFormat::Npm => npm_unmodeled,
        LockFormat::Pnpm => pnpm_unmodeled,
        LockFormat::Yarn => return yarn_unmodeled_changed(old, new),
        LockFormat::NuGet => nuget_unmodeled,
        LockFormat::Deno => deno_unmodeled,
        LockFormat::Pdm => pdm_unmodeled,
        LockFormat::Pixi => pixi_unmodeled,
        LockFormat::Terraform => terraform_unmodeled,
        LockFormat::Conan => conan_unmodeled,
        LockFormat::Renv => renv_unmodeled,
        _ => return Some(false),
    };
    let (old, new) = (read(old)?, read(new)?);
    Some(
        old.fixed != new.fixed
            || old
                .entries
                .iter()
                .any(|(key, value)| new.entries.get(key).is_some_and(|now| now != value)),
    )
}

/// Everything in a `Cargo.lock` but each package's name, version, source,
/// checksum and dependencies: the format version, `[metadata]`, where version 1
/// keeps checksums, `[patch]`, and any other package key.
fn cargo_unmodeled(text: &str) -> Option<Unmodeled> {
    let document: serde_json::Value = toml_edit::de::from_str(text).ok()?;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in document.as_object()? {
        if key != "package" {
            unmodeled.fixed.insert(key.clone(), value.clone());
            continue;
        }
        for package in value.as_array()? {
            let mut rest = package.as_object()?.clone();
            let identity = ["name", "version", "source"]
                .map(|field| rest.get(field).map(ToString::to_string).unwrap_or_default())
                .join(" ");
            for field in ["name", "version", "source", "checksum", "dependencies"] {
                rest.remove(field);
            }
            if !rest.is_empty() {
                unmodeled
                    .fixed
                    .insert(format!("package {identity}"), rest.into());
            }
        }
    }
    Some(unmodeled)
}

/// What a `package-lock.json` records beyond each installed package's name,
/// version, resolved URL, integrity and dependency names: lockfile-level
/// fields, workspace links, and every other field of a `node_modules` entry,
/// such as its dependency ranges, install script, binaries and flags. The
/// project's own entry and workspace entries mirror their manifests, and the
/// `dependencies` tree is read only by npm 6, so those are left out.
fn npm_unmodeled(text: &str) -> Option<Unmodeled> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in root.as_object()? {
        if !matches!(
            key.as_str(),
            "packages" | "dependencies" | "name" | "version"
        ) {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    for (path, value) in root.get("packages")?.as_object()? {
        if value.get("link").and_then(serde_json::Value::as_bool) == Some(true) {
            unmodeled
                .fixed
                .insert(format!("link {path}"), value.clone());
            continue;
        }
        if !path.starts_with("node_modules/") && !path.contains("/node_modules/") {
            continue;
        }
        let mut rest = value.as_object()?.clone();
        let identity = ["name", "version", "resolved", "integrity"]
            .map(|field| {
                rest.remove(field)
                    .map(|v| v.to_string())
                    .unwrap_or_default()
            })
            .join(" ");
        unmodeled
            .entries
            .insert(format!("{path} {identity}"), rest.into());
    }
    Some(unmodeled)
}

/// What a `pnpm-lock.yaml` records beyond each package's name, version,
/// resolution and dependency names: top-level fields such as `settings`,
/// `overrides` and `patchedDependencies`, and every other field of a
/// `packages` entry, such as its build flag, binaries or peer ranges. The
/// importers, catalogs and root dependencies mirror the manifests, and
/// `snapshots` the packages, so those are left out.
fn pnpm_unmodeled(text: &str) -> Option<Unmodeled> {
    fn push(map: &mut BTreeMap<String, serde_json::Value>, key: String, line: &str) {
        if let serde_json::Value::String(text) = map
            .entry(key)
            .or_insert_with(|| serde_json::Value::String(String::new()))
        {
            text.push_str(line);
            text.push('\n');
        }
    }
    let mut unmodeled = Unmodeled::default();
    let mut top = String::new();
    let mut entry = String::new();
    let mut modeled = true;
    for raw in text.lines() {
        let Some((indent, line, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 {
            top = trimmed.split(':').next().unwrap_or_default().to_owned();
            entry.clear();
            modeled = true;
        }
        match top.as_str() {
            "importers"
            | "catalogs"
            | "dependencies"
            | "devDependencies"
            | "optionalDependencies"
            | "specifiers"
            | "snapshots" => {}
            "packages" if indent > 0 => {
                if indent == 2 {
                    // Every entry is compared, also one with no unmodeled field yet.
                    entry = trimmed.to_owned();
                    unmodeled
                        .entries
                        .entry(entry.clone())
                        .or_insert_with(|| serde_json::Value::String(String::new()));
                    modeled = true;
                    continue;
                }
                if indent == 4 {
                    modeled = trimmed.starts_with("resolution:")
                        || matches!(trimmed, "dependencies:" | "optionalDependencies:");
                }
                if !modeled && !entry.is_empty() {
                    push(&mut unmodeled.entries, entry.clone(), line);
                }
            }
            "packages" => {}
            _ => push(&mut unmodeled.fixed, top.clone(), line),
        }
    }
    Some(unmodeled)
}

/// A `yarn.lock` revision as `__metadata` lines, the package each header range
/// resolves to, and each package's lines outside the model. `None` when it does
/// not parse, or when a header lists ranges of different packages, which would
/// resolve one package's range to another's entry.
type YarnRanges = (
    Vec<String>,
    BTreeMap<String, Key>,
    BTreeMap<Key, Vec<String>>,
);

fn yarn_ranges(text: &str) -> Option<YarnRanges> {
    let mut metadata = Vec::new();
    let mut ranges = BTreeMap::new();
    let mut rest: BTreeMap<Key, Vec<String>> = BTreeMap::new();
    for entry in yarn_entries(text)? {
        if entry.metadata {
            metadata.extend(entry.rest);
            continue;
        }
        let targets: BTreeSet<&str> = entry
            .descriptors
            .iter()
            .filter_map(|descriptor| yarn_range_target(descriptor))
            .collect();
        let resolved = entry
            .source
            .as_deref()
            .filter(|s| !s.contains("://") && !s.contains(' '))
            .and_then(split_npm_descriptor)
            .map(|(name, _)| name);
        if targets.len() > 1
            || resolved.is_some_and(|name| !targets.is_empty() && !targets.contains(name))
        {
            return None;
        }
        let key = (entry.name(), entry.version.clone()?, entry.source.clone());
        for descriptor in &entry.descriptors {
            ranges.insert(descriptor.clone(), key.clone());
        }
        rest.entry(key).or_default().extend(entry.rest);
    }
    Some((metadata, ranges, rest))
}

/// Whether two `yarn.lock` revisions differ outside the package model:
/// `__metadata`, a range that now resolves to another version both revisions
/// lock, or the other lines of a package both revisions lock, such as its
/// dependency ranges, binaries or link type.
fn yarn_unmodeled_changed(old: &str, new: &str) -> Option<bool> {
    let (old_metadata, old_ranges, old_rest) = yarn_ranges(old)?;
    let (new_metadata, new_ranges, new_rest) = yarn_ranges(new)?;
    let moved = old_ranges.iter().any(|(range, was)| {
        new_ranges.get(range).is_some_and(|now| {
            now != was && new_rest.contains_key(was) && old_rest.contains_key(now)
        })
    });
    let reshaped = old_rest
        .iter()
        .any(|(key, lines)| new_rest.get(key).is_some_and(|now| now != lines));
    Some(old_metadata != new_metadata || moved || reshaped)
}

/// The package a Yarn header range resolves to: `alias@npm:real@^1` resolves to `real`.
fn yarn_range_target(descriptor: &str) -> Option<&str> {
    let (name, range) = split_npm_descriptor(descriptor)?;
    Some(
        range
            .strip_prefix("npm:")
            .and_then(split_npm_descriptor)
            .map_or(name, |(target, _)| target),
    )
}

/// The ranges a Yarn header lists: Classic separates quoted or bare ranges with
/// commas, Berry quotes them all in one string.
fn yarn_descriptors(header: &str) -> Vec<String> {
    let mut descriptors = Vec::new();
    let mut rest = header;
    loop {
        let (item, tail) = match find_unquoted(rest, |c| c == ',') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        for part in unquote_lock_scalar(item).split(", ") {
            let part = part.trim();
            if !part.is_empty() {
                descriptors.push(part.to_owned());
            }
        }
        match tail {
            Some(tail) => rest = tail,
            None => return descriptors,
        }
    }
}

fn describe_from_hunks(
    path: &str,
    format: LockFormat,
    first: usize,
    last: usize,
    new_file: bool,
    deleted_file: bool,
    hunk_lines: &[&str],
) -> Option<Section> {
    let changes = if new_file {
        compare_format(format, "", &collect_prefixed(hunk_lines, '+'))?
    } else if deleted_file {
        compare_format(format, &collect_prefixed(hunk_lines, '-'), "")?
    } else {
        compare_hunks(format, hunk_lines)?
    };
    Some(section_from_changes(path, first, last, changes))
}

/// A blob's text, empty for an absent side. A working-tree side has no blob yet, so
/// the file is read when its hash matches the patch.
fn revision(id: &str, path: Option<&str>, cwd: &Path) -> Option<String> {
    if !id.is_empty() && id.bytes().all(|b| b == b'0') {
        return Some(String::new());
    }
    if !id.bytes().all(|b| b.is_ascii_hexdigit()) || id.len() < 4 {
        return None;
    }
    if let Some(text) = git(cwd, &["cat-file", "blob", id]) {
        return Some(text);
    }
    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let file = Path::new(top.trim_end()).join(path?);
    let hash = git(cwd, &["hash-object", "--", file.to_str()?])?;
    hash.starts_with(id)
        .then(|| std::fs::read_to_string(&file).ok())
        .flatten()
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        // A partial clone would otherwise fetch a missing blob from its remote.
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

#[derive(Deserialize)]
struct Lock {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Default)]
struct Changes {
    added: Vec<String>,
    removed: Vec<String>,
    updated: Vec<String>,
    links: Vec<String>,
    flags: Vec<String>,
}

/// A package's name, version and source: one version can be locked from several
/// sources, such as the registry and a repository.
type Key = (String, String, Option<String>);

fn merge_deps(existing: &mut Vec<String>, deps: impl IntoIterator<Item = String>) {
    let mut merged: BTreeSet<String> = existing.drain(..).collect();
    merged.extend(deps);
    *existing = merged.into_iter().collect();
}

fn join_nonempty<S: AsRef<str>>(items: impl IntoIterator<Item = S>, sep: &str) -> Option<String> {
    let mut out = String::new();
    for item in items {
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(item.as_ref());
    }
    (!out.is_empty()).then_some(out)
}

fn format_kv_iter<'a>(
    iter: impl Iterator<Item = (&'a String, &'a serde_json::Value)>,
) -> Option<String> {
    join_nonempty(
        iter.map(|(k, v)| match v {
            serde_json::Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={other}"),
        }),
        ", ",
    )
}

fn val_str<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    val.get(key)?.as_str()
}

fn obj_str<'a>(obj: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    obj.get(key)?.as_str()
}

fn obj_nonempty<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    obj_str(obj, key).filter(|s| !s.is_empty())
}

fn json_dep_keys(val: &serde_json::Value, fields: &[&str]) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    for field in fields {
        if let Some(map) = val.get(*field).and_then(serde_json::Value::as_object) {
            deps.extend(map.keys().cloned());
        }
    }
    deps
}

fn indent_line(raw: &str, skip_comments: bool) -> Option<(usize, &str, &str)> {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    let trimmed = line.trim();
    if trimmed.is_empty() || (skip_comments && trimmed.starts_with('#')) {
        return None;
    }
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    Some((indent, line, trimmed))
}

fn find_unquoted(s: &str, pred: impl Fn(char) -> bool) -> Option<usize> {
    let mut quote = None;
    for (idx, ch) in s.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if pred(ch) => return Some(idx),
            _ => {}
        }
    }
    None
}

/// The packages of a `Cargo.lock` by key, or `None` when one repeats, which Cargo
/// does not write.
fn packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let lock: Lock = toml_edit::de::from_str(text).ok()?;
    let mut packages = BTreeMap::new();
    for package in lock.package {
        let key = (
            package.name.clone(),
            package.version.clone(),
            package.source.clone(),
        );
        if packages.insert(key, package).is_some() {
            return None;
        }
    }
    Some(packages)
}

/// The locked third-party packages of an npm `package-lock.json` (v2/v3 `"packages"`).
fn npm_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let entries = root.get("packages")?.as_object()?;
    let mut packages = BTreeMap::new();
    for (pkg_path, value) in entries {
        if pkg_path.is_empty()
            || value.get("link").and_then(serde_json::Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(tail) = pkg_path
            .rsplit_once("/node_modules/")
            .map(|(_, t)| t)
            .or_else(|| pkg_path.strip_prefix("node_modules/"))
        else {
            continue;
        };
        let name = val_str(value, "name").unwrap_or(tail).to_owned();
        let version = val_str(value, "version")?.to_owned();
        let source = val_str(value, "resolved").map(str::to_owned);
        let checksum = val_str(value, "integrity").map(str::to_owned);
        let deps = json_dep_keys(value, &["dependencies", "optionalDependencies"]);
        insert_merged(&mut packages, name, version, source, checksum, deps)?;
    }
    Some(packages)
}

#[derive(Deserialize)]
struct UvLock {
    #[serde(default)]
    package: Vec<UvPackage>,
}

#[derive(Deserialize)]
struct UvPackage {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    source: Option<serde_json::Value>,
    #[serde(default)]
    dependencies: Vec<UvDep>,
    #[serde(default)]
    sdist: Option<UvArtifact>,
    #[serde(default)]
    wheels: Vec<UvArtifact>,
}

#[derive(Deserialize)]
struct UvDep {
    name: String,
}

#[derive(Deserialize)]
struct UvArtifact {
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

/// The locked packages of a Python `uv.lock`.
fn uv_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let lock: UvLock = toml_edit::de::from_str(text).ok()?;
    let mut packages: BTreeMap<Key, Package> = BTreeMap::new();
    for pkg in lock.package {
        let Some(version) = pkg.version.filter(|v| !v.is_empty()) else {
            continue;
        };
        let source = pkg.source.as_ref().and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Object(map) => format_kv_iter(map.iter()),
            _ => None,
        });
        let mut hashes: BTreeSet<String> = BTreeSet::new();
        for artifact in pkg.sdist.into_iter().chain(pkg.wheels) {
            if let Some(hash) = artifact.hash {
                hashes.insert(hash);
            }
            if let Some(url) = artifact.url {
                hashes.insert(format!("url={url}"));
            }
        }
        let deps: BTreeSet<String> = pkg.dependencies.into_iter().map(|d| d.name).collect();
        let key = (pkg.name.clone(), version.clone(), source.clone());
        // Duplicate `[[package]]` with the same identity fails closed so a
        // hashless or tampered duplicate can never be silently merged away.
        if packages.contains_key(&key) {
            return None;
        }
        packages.insert(
            key,
            Package {
                name: pkg.name,
                version,
                source,
                checksum: join_nonempty(hashes, ", "),
                dependencies: deps.into_iter().collect(),
            },
        );
    }
    Some(packages)
}

/// The locked module checksums of a Go `go.sum`.
fn gosum_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let mut grouped: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut fields = line.split_whitespace();
        let (Some(module), Some(raw_version), Some(hash), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return None;
        };
        if !hash.contains(':') {
            return None;
        }
        let (version, kind) = match raw_version.strip_suffix("/go.mod") {
            Some(version) => (version, "go.mod"),
            None => (raw_version, "zip"),
        };
        grouped
            .entry((module.to_owned(), version.to_owned()))
            .or_default()
            .insert(format!("{kind}:{hash}"));
    }
    let mut packages = BTreeMap::new();
    for ((name, version), hashes) in grouped {
        packages.insert(
            (name.clone(), version.clone(), None),
            Package {
                name,
                version,
                source: None,
                checksum: join_nonempty(hashes, ", "),
                dependencies: Vec::new(),
            },
        );
    }
    Some(packages)
}

/// Insert a parsed package, merging dependency sets when the same
/// `(name, version, source)` appears in several locations with matching checksums.
/// Returns `None` if checksums conflict for the same key.
fn insert_merged(
    packages: &mut BTreeMap<Key, Package>,
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    deps: BTreeSet<String>,
) -> Option<()> {
    let key = (name.clone(), version.clone(), source.clone());
    match packages.get_mut(&key) {
        Some(existing) => {
            if existing.checksum != checksum {
                return None;
            }
            merge_deps(&mut existing.dependencies, deps);
        }
        None => {
            packages.insert(
                key,
                Package {
                    name,
                    version,
                    source,
                    checksum,
                    dependencies: deps.into_iter().collect(),
                },
            );
        }
    }
    Some(())
}

fn unquote_lock_scalar(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn split_npm_descriptor(spec: &str) -> Option<(&str, &str)> {
    let spec = unquote_lock_scalar(spec);
    let start = spec.chars().next()?.len_utf8();
    let at = spec[start..].find('@')? + start;
    let (name, rest) = (&spec[..at], &spec[at + 1..]);
    (!name.is_empty() && !rest.is_empty()).then_some((name, rest))
}

fn first_unquoted_item(header: &str) -> &str {
    find_unquoted(header, |c| c == ',').map_or(header, |i| &header[..i])
}

fn yaml_key(line: &str) -> Option<&str> {
    find_unquoted(line, |c| c == ':').map(|i| unquote_lock_scalar(&line[..i]))
}

fn yarn_dep_name(line: &str) -> Option<&str> {
    yaml_key(line).filter(|k| !k.is_empty()).or_else(|| {
        find_unquoted(line, |c| c.is_ascii_whitespace())
            .map(|i| unquote_lock_scalar(&line[..i]))
            .filter(|n| !n.is_empty())
    })
}

/// One entry of a Yarn lockfile.
#[derive(Default)]
struct YarnEntry {
    /// The ranges its header lists, such as `left-pad@^1.3.0`.
    descriptors: Vec<String>,
    header_name: String,
    version: Option<String>,
    source: Option<String>,
    checksum: Option<String>,
    deps: BTreeSet<String>,
    /// Its lines the package model leaves out.
    rest: Vec<String>,
    sub: Option<&'static str>,
    /// `__metadata`, which locks no package.
    metadata: bool,
}

impl YarnEntry {
    /// The package name: the resolution's when it names one, else the header's.
    fn name(&self) -> String {
        self.source
            .as_deref()
            .filter(|s| !s.contains("://") && !s.contains(' '))
            .and_then(|s| split_npm_descriptor(s).map(|(n, _)| n.to_owned()))
            .unwrap_or_else(|| self.header_name.clone())
    }
}

/// The entries of a Yarn lockfile (Classic v1 or Berry v2+ YAML).
fn yarn_entries(text: &str) -> Option<Vec<YarnEntry>> {
    let mut entries = Vec::new();
    let mut current: Option<YarnEntry> = None;
    for raw in text.lines() {
        let Some((indent, line, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 {
            entries.extend(current.take());
            let header = line.trim_end().strip_suffix(':')?;
            current = Some(if unquote_lock_scalar(header) == "__metadata" {
                YarnEntry {
                    metadata: true,
                    ..YarnEntry::default()
                }
            } else {
                let (name, _) = split_npm_descriptor(first_unquoted_item(header))?;
                YarnEntry {
                    header_name: name.to_owned(),
                    descriptors: yarn_descriptors(header),
                    ..YarnEntry::default()
                }
            });
            continue;
        }
        let entry = current.as_mut()?;
        if entry.metadata {
            entry.rest.push(format!("{indent} {trimmed}"));
            continue;
        }
        let mut modeled = false;
        if indent == 2 {
            entry.sub = None;
            if matches!(trimmed, "dependencies:" | "optionalDependencies:") {
                entry.sub = Some("deps");
            } else if trimmed.ends_with(':') {
                entry.sub = Some("other");
            } else if let Some((k, v, colon)) = trimmed
                .split_once(':')
                .filter(|(k, _)| !k.contains(' '))
                .map(|(k, v)| (k, v, true))
                .or_else(|| trimmed.split_once(' ').map(|(k, v)| (k, v, false)))
            {
                let v = unquote_lock_scalar(v);
                if !v.is_empty() {
                    let field = match k {
                        "version" => Some(&mut entry.version),
                        "resolved" => Some(&mut entry.source),
                        "resolution" if colon => Some(&mut entry.source),
                        "integrity" => Some(&mut entry.checksum),
                        "checksum" if colon => Some(&mut entry.checksum),
                        _ => None,
                    };
                    if let Some(field) = field {
                        *field = Some(v.to_owned());
                        modeled = true;
                    }
                }
            }
        } else if indent >= 4
            && entry.sub == Some("deps")
            && let Some(dep) = yarn_dep_name(trimmed)
        {
            entry.deps.insert(dep.to_owned());
        }
        if !modeled {
            entry.rest.push(format!("{indent} {trimmed}"));
        }
    }
    entries.extend(current);
    Some(entries)
}

/// The locked packages of a Yarn lockfile (Classic v1 or Berry v2+ YAML).
fn yarn_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let mut packages = BTreeMap::new();
    for entry in yarn_entries(text)? {
        if entry.metadata {
            continue;
        }
        let name = entry.name();
        insert_merged(
            &mut packages,
            name,
            entry.version?,
            entry.source,
            entry.checksum,
            entry.deps,
        )?;
    }
    Some(packages)
}

fn parse_pnpm_key(raw: &str) -> Option<(String, String)> {
    let key = unquote_lock_scalar(raw.trim().strip_suffix(':')?).trim_start_matches('/');
    let base = key.split('(').next().unwrap_or(key);
    let (name, version) = split_npm_descriptor(base)?;
    Some((name.to_owned(), version.to_owned()))
}

fn parse_inline_yaml_map(map: &str) -> Option<Vec<(String, String)>> {
    let inner = map.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut pairs = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut chars = inner.char_indices().peekable();
    let push_item = |raw: &str, pairs: &mut Vec<(String, String)>| -> Option<()> {
        let item = raw.trim();
        if item.is_empty() {
            return Some(());
        }
        let (k, v) = item.split_once(':')?;
        let key = unquote_lock_scalar(k);
        if key.is_empty() {
            return None;
        }
        pairs.push((key.to_owned(), unquote_lock_scalar(v).to_owned()));
        Some(())
    };
    while let Some((idx, ch)) = chars.next() {
        match quote {
            Some('"') => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = None;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                        chars.next();
                    } else {
                        quote = None;
                    }
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '{' | '}' => return None,
                ',' => {
                    push_item(&inner[start..idx], &mut pairs)?;
                    start = idx + 1;
                }
                _ => {}
            },
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    if start < inner.len() {
        push_item(&inner[start..], &mut pairs)?;
    }
    Some(pairs)
}

/// The locked packages of a pnpm `pnpm-lock.yaml` (v6 and v9).
fn pnpm_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        Packages,
        Snapshots,
    }
    #[derive(Default)]
    struct PkgEntry {
        name: String,
        version: String,
        source: Option<String>,
        registry: Option<String>,
        repo: Option<String>,
        commit: Option<String>,
        checksum: Option<String>,
        deps: BTreeSet<String>,
        sub: Option<&'static str>,
    }
    impl PkgEntry {
        fn set_resolution(&mut self, key: &str, val: &str) {
            if val.is_empty() {
                return;
            }
            match key {
                "integrity" => self.checksum = Some(val.to_owned()),
                "tarball" | "directory" => self.source = Some(val.to_owned()),
                "registry" => self.registry = Some(val.to_owned()),
                "repo" => self.repo = Some(val.to_owned()),
                "commit" => self.commit = Some(val.to_owned()),
                _ => {}
            }
        }
    }
    let flush_pkg = |entry: PkgEntry, packages: &mut BTreeMap<Key, Package>| -> Option<()> {
        let repo_src = match (entry.repo, entry.commit) {
            (Some(repo), Some(commit)) => Some(format!("{repo}@{commit}")),
            (Some(repo), None) => Some(repo),
            _ => None,
        };
        let base_src = entry
            .source
            .or(repo_src)
            .or_else(|| is_url_or_vcs_spec(&entry.version).then(|| entry.version.clone()));
        let source = match (entry.registry, base_src) {
            (Some(reg), Some(src)) => Some(format!("registry:{reg} | {src}")),
            (Some(reg), None) => Some(format!("registry:{reg}")),
            (None, Some(src)) => Some(src),
            (None, None) => None,
        };
        insert_merged(
            packages,
            entry.name,
            entry.version,
            source,
            entry.checksum,
            entry.deps,
        )
    };
    let mut packages = BTreeMap::new();
    let mut snapshot_deps: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut section = Section::Other;
    let mut saw_header = false;
    let mut current_pkg: Option<PkgEntry> = None;
    let mut current_snap: Option<(String, String, Option<&'static str>)> = None;

    for raw in text.lines() {
        let Some((indent, _, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 {
            if let Some(pkg) = current_pkg.take() {
                flush_pkg(pkg, &mut packages)?;
            }
            current_snap = None;
            section = match trimmed {
                "packages:" => {
                    saw_header = true;
                    Section::Packages
                }
                "packages: {}" => {
                    saw_header = true;
                    Section::Other
                }
                "snapshots:" => Section::Snapshots,
                _ if trimmed.starts_with("lockfileVersion:") => {
                    saw_header = true;
                    Section::Other
                }
                _ => Section::Other,
            };
            continue;
        }
        match section {
            Section::Packages => {
                if indent == 2 {
                    if let Some(pkg) = current_pkg.take() {
                        flush_pkg(pkg, &mut packages)?;
                    }
                    let (name, version) = parse_pnpm_key(trimmed)?;
                    current_pkg = Some(PkgEntry {
                        name,
                        version,
                        ..PkgEntry::default()
                    });
                } else if indent == 4
                    && let Some(pkg) = current_pkg.as_mut()
                {
                    pkg.sub = None;
                    if let Some(rest) = trimmed.strip_prefix("resolution:").map(str::trim) {
                        if rest.starts_with('{') {
                            for (k, v) in parse_inline_yaml_map(rest)? {
                                pkg.set_resolution(&k, &v);
                            }
                        } else if rest.is_empty() {
                            pkg.sub = Some("resolution");
                        }
                    } else if matches!(trimmed, "dependencies:" | "optionalDependencies:") {
                        pkg.sub = Some("deps");
                    } else if trimmed.ends_with(':') {
                        pkg.sub = Some("other");
                    }
                } else if indent >= 6
                    && let Some(pkg) = current_pkg.as_mut()
                {
                    match pkg.sub {
                        Some("resolution") => {
                            if let Some((k, v)) = trimmed.split_once(':') {
                                pkg.set_resolution(unquote_lock_scalar(k), unquote_lock_scalar(v));
                            }
                        }
                        Some("deps") => {
                            if let Some(dep) = yaml_key(trimmed).filter(|d| !d.is_empty()) {
                                pkg.deps.insert(dep.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
            Section::Snapshots => {
                if indent == 2 {
                    current_snap = parse_pnpm_key(trimmed).map(|(n, v)| (n, v, None));
                } else if indent == 4
                    && let Some((_, _, sub)) = current_snap.as_mut()
                {
                    *sub = matches!(trimmed, "dependencies:" | "optionalDependencies:")
                        .then_some("deps");
                } else if indent >= 6
                    && let Some((name, version, Some("deps"))) = current_snap.as_ref()
                    && let Some(dep) = yaml_key(trimmed).filter(|d| !d.is_empty())
                {
                    snapshot_deps
                        .entry((name.clone(), version.clone()))
                        .or_default()
                        .insert(dep.to_owned());
                }
            }
            Section::Other => {}
        }
    }
    if let Some(pkg) = current_pkg {
        flush_pkg(pkg, &mut packages)?;
    }
    if !saw_header {
        return None;
    }
    for ((name, version), deps) in snapshot_deps {
        for pkg in packages.values_mut() {
            if pkg.name == name && pkg.version == version {
                merge_deps(&mut pkg.dependencies, deps.iter().cloned());
            }
        }
    }
    Some(packages)
}

/// Remove trailing commas before `]` or `}` outside JSON strings so Bun's JSONC
/// `bun.lock` parses as standard JSON.
fn strip_jsonc_trailing_commas(text: &str) -> Cow<'_, str> {
    if !text.contains(',') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut chunk_start = 0;
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b',' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if matches!(bytes.get(j), Some(b']' | b'}')) {
                out.push_str(&text[chunk_start..i]);
                i += 1;
                chunk_start = i;
                continue;
            }
        }
        i += 1;
    }
    if chunk_start == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[chunk_start..]);
    Cow::Owned(out)
}

/// The locked third-party packages of a Bun `bun.lock` (text JSONC format).
fn bun_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let clean = strip_jsonc_trailing_commas(text);
    let root: serde_json::Value = serde_json::from_str(&clean).ok()?;
    root.get("lockfileVersion")?;
    let entries = root.get("packages")?.as_object()?;
    let mut packages = BTreeMap::new();
    let arr_str = |arr: &[serde_json::Value], idx: usize| {
        arr.get(idx)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    for value in entries.values() {
        let arr = value.as_array()?;
        let (name, version) = split_npm_descriptor(arr.first()?.as_str()?)?;
        if version.starts_with("workspace:") {
            continue;
        }
        let (source, deps_val, checksum) = if arr.get(1).is_some_and(serde_json::Value::is_object) {
            let src = is_url_or_vcs_spec(version).then(|| version.to_owned());
            (src, arr.get(1), arr_str(arr, 2))
        } else {
            let src =
                arr_str(arr, 1).or_else(|| is_url_or_vcs_spec(version).then(|| version.to_owned()));
            (src, arr.get(2), arr_str(arr, 3))
        };
        let deps = deps_val
            .map(|m| json_dep_keys(m, &["dependencies", "optionalDependencies"]))
            .unwrap_or_default();
        insert_merged(
            &mut packages,
            name.to_owned(),
            version.to_owned(),
            source,
            checksum,
            deps,
        )?;
    }
    Some(packages)
}

#[derive(Deserialize)]
struct PoetryLock {
    #[serde(default)]
    package: Vec<PoetryPackage>,
    #[serde(default)]
    metadata: Option<PoetryMetadata>,
}

#[derive(Deserialize)]
struct PoetryMetadata {
    #[serde(default)]
    files: BTreeMap<String, Vec<PoetryFile>>,
}

#[derive(Deserialize)]
struct PoetryPackage {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    files: Vec<PoetryFile>,
    #[serde(default)]
    dependencies: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct PoetryFile {
    #[serde(default)]
    hash: Option<String>,
}

/// The locked packages of a Python `poetry.lock` (v1 and v2).
fn poetry_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let lock: PoetryLock = toml_edit::de::from_str(text).ok()?;
    if lock.metadata.is_none() && lock.package.is_empty() {
        return None;
    }
    let meta_files = lock.metadata.as_ref().map(|m| &m.files);
    let mut packages = BTreeMap::new();
    for pkg in lock.package {
        let source = pkg.source.as_ref().and_then(|m| format_kv_iter(m.iter()));
        let mut hashes: BTreeSet<String> = pkg
            .files
            .into_iter()
            .filter_map(|f| f.hash.filter(|h| !h.is_empty()))
            .collect();
        if hashes.is_empty()
            && let Some(files) = meta_files.and_then(|m| m.get(&pkg.name))
        {
            hashes.extend(
                files
                    .iter()
                    .filter_map(|f| f.hash.as_ref().filter(|h| !h.is_empty()).cloned()),
            );
        }
        let deps: BTreeSet<String> = pkg.dependencies.into_keys().collect();
        insert_merged(
            &mut packages,
            pkg.name,
            pkg.version,
            source,
            join_nonempty(hashes, ", "),
            deps,
        )?;
    }
    Some(packages)
}

fn parse_gem_spec(trimmed: &str) -> Option<(String, String)> {
    let (name, rest) = trimmed.split_once(" (")?;
    let version = rest.strip_suffix(')')?;
    (!name.is_empty() && !name.contains(' ') && !version.is_empty())
        .then(|| (name.to_owned(), version.to_owned()))
}

fn parse_gem_checksum_line(trimmed: &str) -> Option<(String, String, &str)> {
    let (spec_part, rest) = trimmed.split_once(") ")?;
    let hash = rest.trim();
    if hash.is_empty() {
        return None;
    }
    let (name, version) = parse_gem_spec(&format!("{spec_part})"))?;
    Some((name, version, hash))
}

/// The locked gems of a Ruby Bundler `Gemfile.lock`.
fn gemfile_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Gem,
        Git,
        Path,
        Checksums,
        Other,
    }
    let mut section = Section::None;
    let mut saw_header = false;
    let mut in_specs = false;
    let mut remotes: Vec<String> = Vec::new();
    let mut revision: Option<String> = None;
    let mut current_gem: Option<(String, String, Option<String>, BTreeSet<String>)> = None;
    let mut packages: BTreeMap<Key, Package> = BTreeMap::new();
    let mut checksums: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();

    let flush_gem = |gem: Option<(String, String, Option<String>, BTreeSet<String>)>,
                     packages: &mut BTreeMap<Key, Package>|
     -> Option<()> {
        if let Some((name, version, source, deps)) = gem {
            insert_merged(packages, name, version, source, None, deps)?;
        }
        Some(())
    };

    for raw in text.lines() {
        let Some((indent, _, trimmed)) = indent_line(raw, false) else {
            flush_gem(current_gem.take(), &mut packages)?;
            in_specs = false;
            continue;
        };
        if indent == 0 {
            flush_gem(current_gem.take(), &mut packages)?;
            in_specs = false;
            remotes.clear();
            revision = None;
            section = match trimmed {
                "GEM" => Section::Gem,
                "GIT" => Section::Git,
                "PATH" => Section::Path,
                "CHECKSUMS" => Section::Checksums,
                "PLATFORMS" | "DEPENDENCIES" | "RUBY VERSION" | "BUNDLED WITH" => Section::Other,
                _ => return None,
            };
            saw_header = true;
            continue;
        }
        match section {
            Section::Gem | Section::Git | Section::Path => {
                if indent == 2 {
                    flush_gem(current_gem.take(), &mut packages)?;
                    if let Some(remote) = trimmed.strip_prefix("remote:").map(str::trim)
                        && !remote.is_empty()
                    {
                        remotes.push(remote.to_owned());
                    } else if let Some(rev) = trimmed.strip_prefix("revision:").map(str::trim)
                        && !rev.is_empty()
                    {
                        revision = Some(rev.to_owned());
                    } else if trimmed == "specs:" {
                        in_specs = true;
                    }
                } else if in_specs && indent == 4 {
                    flush_gem(current_gem.take(), &mut packages)?;
                    let (name, version) = parse_gem_spec(trimmed)?;
                    let remote = remotes.join(", ");
                    let source = match section {
                        Section::Git => match (remote.is_empty(), &revision) {
                            (false, Some(rev)) => Some(format!("git:{remote}@{rev}")),
                            (false, None) => Some(format!("git:{remote}")),
                            (true, Some(rev)) => Some(format!("git:{rev}")),
                            (true, None) => None,
                        },
                        Section::Path => (!remote.is_empty()).then(|| format!("path:{remote}")),
                        Section::Gem => (!remote.is_empty()).then_some(remote),
                        _ => None,
                    };
                    current_gem = Some((name, version, source, BTreeSet::new()));
                } else if in_specs
                    && indent >= 6
                    && let Some((_, _, _, deps)) = current_gem.as_mut()
                    && let Some(dep) = trimmed.split_whitespace().next()
                {
                    deps.insert(dep.to_owned());
                }
            }
            Section::Checksums if indent == 2 => {
                if let Some((name, version, hash)) = parse_gem_checksum_line(trimmed) {
                    checksums
                        .entry((name, version))
                        .or_default()
                        .insert(hash.to_owned());
                }
            }
            _ => {}
        }
    }
    flush_gem(current_gem.take(), &mut packages)?;
    if !saw_header {
        return None;
    }
    for ((name, version), hashes) in checksums {
        let joined = join_nonempty(hashes, ", ");
        for pkg in packages.values_mut() {
            if pkg.name == name && pkg.version == version {
                pkg.checksum.clone_from(&joined);
            }
        }
    }
    Some(packages)
}

/// The locked packages of a PHP Composer `composer.lock`.
fn composer_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let main = root.get("packages")?.as_array()?;
    let mut packages = BTreeMap::new();
    let lists = [
        Some(main),
        root.get("packages-dev")
            .and_then(serde_json::Value::as_array),
    ];
    for entry in lists.into_iter().flatten().flatten() {
        let name = val_str(entry, "name")?.to_owned();
        let version = val_str(entry, "version")?.to_owned();
        let src_obj = entry.get("source").and_then(serde_json::Value::as_object);
        let dist_obj = entry.get("dist").and_then(serde_json::Value::as_object);
        let src_url = src_obj.and_then(|o| obj_nonempty(o, "url"));
        let dist_url = dist_obj.and_then(|o| obj_nonempty(o, "url"));
        let source = match (src_url, dist_url) {
            (Some(s), Some(d)) if s != d => Some(format!("{s} | {d}")),
            (Some(s), _) => Some(s.to_owned()),
            (None, Some(d)) => Some(d.to_owned()),
            (None, None) => None,
        };
        let mut hashes = BTreeSet::new();
        for (obj, key, prefix) in [
            (dist_obj, "shasum", "shasum"),
            (dist_obj, "reference", "dist-ref"),
            (src_obj, "reference", "src-ref"),
        ] {
            if let Some(val) = obj.and_then(|o| obj_nonempty(o, key)) {
                hashes.insert(format!("{prefix}:{val}"));
            }
        }
        let deps = entry
            .get("require")
            .and_then(serde_json::Value::as_object)
            .map(|req| req.keys().filter(|d| d.contains('/')).cloned().collect())
            .unwrap_or_default();
        insert_merged(
            &mut packages,
            name,
            version,
            source,
            join_nonempty(hashes, ", "),
            deps,
        )?;
    }
    Some(packages)
}

fn split_nonempty_kv(trimmed: &str) -> Option<(&str, &str)> {
    let (k, v) = trimmed.split_once(':')?;
    let (key, val) = (unquote_lock_scalar(k), unquote_lock_scalar(v));
    (!key.is_empty() && !val.is_empty()).then_some((key, val))
}

/// Shorten a VCS revision to 12 chars while keeping any `[redacted:...]` marker intact
/// so two distinct redacted revisions never collide and markers are never chopped mid-tag.
fn short_rev(rev: &str) -> &str {
    if rev.contains("[redacted:") {
        rev
    } else {
        short_slice(rev, 12)
    }
}

fn format_flake_source(locked: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let kind = obj_str(locked, "type").unwrap_or("unknown");
    if let (Some(owner), Some(repo)) = (obj_str(locked, "owner"), obj_str(locked, "repo")) {
        return Some(match obj_str(locked, "host") {
            Some(host) => format!("{kind}:{host}/{owner}/{repo}"),
            None => format!("{kind}:{owner}/{repo}"),
        });
    }
    if let Some(url) = obj_str(locked, "url") {
        return Some(format!("{kind}:{url}"));
    }
    if let Some(path) = obj_str(locked, "path") {
        return Some(format!("{kind}:{path}"));
    }
    Some(kind.to_owned())
}

/// The locked flake inputs of a Nix `flake.lock`.
fn flake_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_name = val_str(&root, "root")?;
    root.get("version")?.as_u64()?;
    let nodes = root.get("nodes")?.as_object()?;
    let mut packages = BTreeMap::new();
    for (name, node) in nodes {
        if name == root_name {
            continue;
        }
        let Some(locked) = node.get("locked").and_then(serde_json::Value::as_object) else {
            continue;
        };
        let version = if let Some(rev) = obj_str(locked, "rev") {
            short_rev(rev).to_owned()
        } else if let Some(ts) = locked
            .get("lastModified")
            .and_then(serde_json::Value::as_i64)
        {
            format!("t{ts}")
        } else {
            "unversioned".to_owned()
        };
        let source = format_flake_source(locked);
        let checksum = obj_nonempty(locked, "narHash").map(str::to_owned);
        let deps = json_dep_keys(node, &["inputs"]);
        insert_merged(&mut packages, name.clone(), version, source, checksum, deps)?;
    }
    Some(packages)
}

/// The locked pins of a Swift Package Manager `Package.resolved` (v1, v2 and v3).
fn swift_resolved_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    root.get("version")?.as_u64()?;
    let pins = root
        .get("pins")
        .or_else(|| root.get("object").and_then(|o| o.get("pins")))?
        .as_array()?;
    let mut packages = BTreeMap::new();
    for pin in pins {
        let name = val_str(pin, "identity")
            .or_else(|| val_str(pin, "package"))?
            .to_owned();
        let source = val_str(pin, "location")
            .or_else(|| val_str(pin, "repositoryURL"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let state = pin.get("state")?.as_object()?;
        let revision = obj_nonempty(state, "revision").map(str::to_owned);
        let version = if let Some(ver) = obj_nonempty(state, "version") {
            ver.to_owned()
        } else {
            let short = revision.as_deref().map(short_rev).unwrap_or("unversioned");
            match obj_nonempty(state, "branch") {
                Some(branch) => format!("{branch}@{short}"),
                None => short.to_owned(),
            }
        };
        insert_merged(
            &mut packages,
            name,
            version,
            source,
            revision,
            BTreeSet::new(),
        )?;
    }
    Some(packages)
}

/// Split top-level comma-separated elements inside balanced Elixir `{}`, `[]`, `""`.
fn split_elixir_top_level(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let piece = inner[start..idx].trim();
                if !piece.is_empty() {
                    parts.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn parse_elixir_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.replace("\\\"", "\"").replace("\\\\", "\\"))
}

fn parse_mix_deps(raw: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let Some(inner) = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    else {
        return deps;
    };
    for elem in split_elixir_top_level(inner) {
        let Some(tuple) = elem.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            continue;
        };
        let fields = split_elixir_top_level(tuple);
        if let Some(first) = fields.first().and_then(|s| s.strip_prefix(':')) {
            let dep = unquote_lock_scalar(first);
            if !dep.is_empty() {
                deps.insert(dep.to_owned());
            }
        }
    }
    deps
}

/// The locked dependencies of an Elixir `mix.lock`.
fn mix_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let stripped: Cow<'_, str> = if text.contains('#') {
        let mut buf = String::with_capacity(text.len());
        for line in text.lines() {
            if !line.trim_start().starts_with('#') {
                buf.push_str(line);
                buf.push('\n');
            }
        }
        Cow::Owned(buf)
    } else {
        Cow::Borrowed(text)
    };
    let inner = stripped.trim().strip_prefix("%{")?.strip_suffix('}')?;
    let mut packages = BTreeMap::new();
    for entry in split_elixir_top_level(inner) {
        let (key_raw, value_raw) = if let Some(pair) = entry.split_once("\":") {
            (format!("{}\"", pair.0.trim()), pair.1.trim())
        } else {
            let pair = entry.split_once("=>")?;
            (pair.0.trim().to_owned(), pair.1.trim())
        };
        let name = parse_elixir_string(&key_raw)
            .or_else(|| key_raw.strip_prefix(':').map(str::to_owned))?;
        let tuple_inner = value_raw.strip_prefix('{')?.strip_suffix('}')?;
        let fields = split_elixir_top_level(tuple_inner);
        match fields.first().copied() {
            Some(":hex") => {
                // {:hex, :pkg, "ver", "inner_hash", [:mix], [deps], "repo"[, "outer_hash"]}
                let version = parse_elixir_string(fields.get(2)?)?;
                let inner_hash = parse_elixir_string(fields.get(3)?)?;
                let deps = fields
                    .get(5)
                    .map(|raw| parse_mix_deps(raw))
                    .unwrap_or_default();
                let opt_field = |i: usize| {
                    fields
                        .get(i)
                        .and_then(|raw| parse_elixir_string(raw))
                        .filter(|s| !s.is_empty())
                };
                let source = Some(match opt_field(6) {
                    Some(r) => format!("hex:{r}"),
                    None => "hex".to_owned(),
                });
                let checksum = match opt_field(7) {
                    Some(outer) if outer != inner_hash => Some(format!("{inner_hash}, {outer}")),
                    _ => Some(inner_hash),
                };
                insert_merged(&mut packages, name, version, source, checksum, deps)?;
            }
            Some(":git") => {
                // {:git, "url", "ref", [opts...]}
                let url = parse_elixir_string(fields.get(1)?)?;
                let reference = parse_elixir_string(fields.get(2)?)?;
                let version = short_rev(&reference).to_owned();
                insert_merged(
                    &mut packages,
                    name,
                    version,
                    Some(format!("git:{url}")),
                    Some(reference),
                    BTreeSet::new(),
                )?;
            }
            _ => return None,
        }
    }
    Some(packages)
}

/// The locked dependencies of a Dart / Flutter `pubspec.lock`.
fn pubspec_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TopSection {
        None,
        Packages,
        Sdks,
    }
    #[derive(Default)]
    struct PubspecEntry {
        name: Option<String>,
        version: Option<String>,
        source_kind: Option<String>,
        desc_scalar: Option<String>,
        desc_name: Option<String>,
        url: Option<String>,
        sha256: Option<String>,
        resolved_ref: Option<String>,
        git_ref: Option<String>,
        path: Option<String>,
        relative: Option<String>,
        in_description: bool,
    }
    impl PubspecEntry {
        fn set_desc(&mut self, key: &str, val: &str) -> Option<()> {
            let slot = match key {
                "name" => &mut self.desc_name,
                "url" => &mut self.url,
                "sha256" => &mut self.sha256,
                "resolved-ref" => &mut self.resolved_ref,
                "ref" => &mut self.git_ref,
                "path" => &mut self.path,
                "relative" => &mut self.relative,
                _ => return None,
            };
            if !val.is_empty() {
                *slot = Some(val.to_owned());
            }
            Some(())
        }
    }
    let flush = |entry: PubspecEntry, packages: &mut BTreeMap<Key, Package>| -> Option<()> {
        let Some(name) = entry.name else {
            return Some(());
        };
        let version = entry.version?;
        let source = match entry.source_kind.as_deref() {
            Some("hosted") => {
                if entry.path.is_some() || entry.git_ref.is_some() || entry.relative.is_some() {
                    return None;
                }
                Some(match (entry.url, entry.desc_name) {
                    (Some(url), Some(dname)) => format!("hosted:{url}/{dname}"),
                    (Some(url), None) => format!("hosted:{url}"),
                    (None, Some(dname)) => format!("hosted:{dname}"),
                    (None, None) => "hosted".to_owned(),
                })
            }
            Some("git") => {
                let mut s = match entry.url {
                    Some(url) => format!("git:{url}"),
                    None => "git".to_owned(),
                };
                for (prefix, val) in [
                    ("#", entry.path),
                    ("@", entry.git_ref),
                    (";name=", entry.desc_name),
                    (";relative=", entry.relative),
                ] {
                    if let Some(v) = val {
                        s.push_str(prefix);
                        s.push_str(&v);
                    }
                }
                Some(s)
            }
            Some("path") => {
                if entry.url.is_some() || entry.git_ref.is_some() || entry.desc_name.is_some() {
                    return None;
                }
                let mut s = match entry.path {
                    Some(path) => format!("path:{path}"),
                    None => "path".to_owned(),
                };
                if let Some(rel) = entry.relative {
                    s.push_str(";relative=");
                    s.push_str(&rel);
                }
                Some(s)
            }
            Some("sdk") => {
                if entry.url.is_some()
                    || entry.path.is_some()
                    || entry.git_ref.is_some()
                    || entry.relative.is_some()
                {
                    return None;
                }
                Some(match entry.desc_scalar.or(entry.desc_name) {
                    Some(sdk) => format!("sdk:{sdk}"),
                    None => "sdk".to_owned(),
                })
            }
            Some(_) => return None,
            None => entry.url.or(entry.path),
        };
        let checksum = match (entry.sha256, entry.resolved_ref) {
            (Some(sha), Some(rev)) => Some(format!("{sha} ({rev})")),
            (sha, rev) => sha.or(rev),
        };
        insert_merged(packages, name, version, source, checksum, BTreeSet::new())
    };
    let mut top = TopSection::None;
    let mut saw_packages = false;
    let mut cur = PubspecEntry::default();
    let mut packages = BTreeMap::new();
    for raw in text.lines() {
        let Some((indent, _, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 {
            flush(std::mem::take(&mut cur), &mut packages)?;
            match trimmed {
                "packages:" => {
                    saw_packages = true;
                    top = TopSection::Packages;
                }
                "packages: {}" => {
                    saw_packages = true;
                    top = TopSection::None;
                }
                "sdks:" => top = TopSection::Sdks,
                "sdks: {}" => top = TopSection::None,
                _ => return None,
            }
            continue;
        }
        match top {
            TopSection::Sdks if indent == 2 => {
                let (sdk, constraint) = split_nonempty_kv(trimmed)?;
                insert_merged(
                    &mut packages,
                    format!("sdk:{sdk}"),
                    constraint.to_owned(),
                    Some("sdk-constraint".to_owned()),
                    None,
                    BTreeSet::new(),
                )?;
            }
            TopSection::Packages => match indent {
                2 => {
                    flush(std::mem::take(&mut cur), &mut packages)?;
                    let name = unquote_lock_scalar(trimmed.strip_suffix(':')?);
                    if name.is_empty() {
                        return None;
                    }
                    cur.name = Some(name.to_owned());
                }
                4 => {
                    cur.name.as_ref()?;
                    let (k, v) = trimmed.split_once(':')?;
                    let (key, val) = (unquote_lock_scalar(k), v.trim());
                    cur.in_description = false;
                    match key {
                        "version" | "source" | "dependency" => {
                            let s = unquote_lock_scalar(val);
                            if s.is_empty() {
                                return None;
                            }
                            if key == "version" {
                                cur.version = Some(s.to_owned());
                            } else if key == "source" {
                                cur.source_kind = Some(s.to_owned());
                            }
                        }
                        "description" => {
                            if val.is_empty() {
                                cur.in_description = true;
                            } else if val.starts_with('{') {
                                for (dk, dv) in parse_inline_yaml_map(val)? {
                                    cur.set_desc(&dk, &dv)?;
                                }
                            } else {
                                let s = unquote_lock_scalar(val);
                                if !s.is_empty() {
                                    cur.desc_scalar = Some(s.to_owned());
                                }
                            }
                        }
                        _ => return None,
                    }
                }
                6 if cur.in_description => {
                    let (k, v) = trimmed.split_once(':')?;
                    cur.set_desc(unquote_lock_scalar(k), unquote_lock_scalar(v))?;
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    flush(cur, &mut packages)?;
    saw_packages.then_some(packages)
}

/// The locked `group:artifact:version=configs` coordinates of a Gradle `gradle.lockfile`.
fn gradle_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let mut packages = BTreeMap::new();
    let mut saw_entry = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (coord, configs_raw) = trimmed.split_once('=')?;
        if coord == "empty" {
            if configs_raw.chars().any(char::is_whitespace) {
                return None;
            }
            saw_entry = true;
            continue;
        }
        if coord.chars().any(char::is_whitespace) || configs_raw.chars().any(char::is_whitespace) {
            return None;
        }
        let (group, rest) = coord.split_once(':')?;
        let (artifact, version) = rest.split_once(':')?;
        if group.is_empty() || artifact.is_empty() || version.is_empty() || version.contains(':') {
            return None;
        }
        let configs: BTreeSet<String> = configs_raw
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        insert_merged(
            &mut packages,
            format!("{group}:{artifact}"),
            version.to_owned(),
            None,
            None,
            configs,
        )?;
        saw_entry = true;
    }
    saw_entry.then_some(packages)
}

fn parse_pod_spec(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix("- ")?.trim();
    let rest = rest.strip_suffix(':').unwrap_or(rest).trim();
    let unquoted = unquote_lock_scalar(rest);
    let (name, ver_rest) = unquoted.split_once(" (")?;
    let version = ver_rest.strip_suffix(')')?;
    if name.is_empty()
        || name.contains(' ')
        || version.is_empty()
        || version.chars().any(char::is_whitespace)
        || version.starts_with(['~', '=', '>', '<'])
    {
        return None;
    }
    Some((name.to_owned(), version.to_owned()))
}

fn parse_pod_dep_name(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix("- ")?.trim();
    let unquoted = unquote_lock_scalar(rest);
    let name = unquoted
        .split_once(" (")
        .map_or(unquoted, |(n, _)| n)
        .trim();
    (!name.is_empty() && !name.contains(' ')).then_some(name)
}

/// The locked pods of a CocoaPods `Podfile.lock`.
fn podfile_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Pods,
        SpecRepos,
        SpecChecksums,
        ExternalSources,
        CheckoutOptions,
        CocoaPodsPlugins,
        Other,
    }
    #[derive(Default)]
    struct PodExternal {
        sources: BTreeMap<&'static str, String>,
        pins: BTreeMap<&'static str, String>,
    }
    const POD_EXT_FIELDS: &[(&str, &str, char, bool)] = &[
        (":git", "git", ':', false),
        (":path", "path", ':', false),
        (":http", "http", ':', false),
        (":podspec", "podspec", ':', false),
        (":branch", "branch", '=', false),
        (":tag", "tag", '=', false),
        (":commit", "commit", '=', true),
        (":sha256", "sha256", '=', true),
        (":sha1", "sha1", '=', true),
    ];
    let insert_field =
        |map: &mut BTreeMap<&'static str, String>, key: &'static str, val: String| -> Option<()> {
            if map.get(key).is_some_and(|prev| prev != &val) {
                return None;
            }
            map.insert(key, val);
            Some(())
        };
    let mut section = Section::None;
    let mut saw_pods = false;
    let mut pods: Vec<(String, String, BTreeSet<String>)> = Vec::new();
    let mut repos: BTreeMap<String, String> = BTreeMap::new();
    let mut ext_sources: BTreeMap<String, PodExternal> = BTreeMap::new();
    let mut checksums: BTreeMap<String, String> = BTreeMap::new();
    let mut plugins: Vec<(String, String)> = Vec::new();
    let mut current_repo: Option<String> = None;
    let mut current_ext_pod: Option<String> = None;

    for raw in text.lines() {
        let Some((indent, _, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 {
            current_repo = None;
            current_ext_pod = None;
            section = match trimmed {
                "PODS:" => {
                    saw_pods = true;
                    Section::Pods
                }
                "SPEC REPOS:" => Section::SpecRepos,
                "SPEC CHECKSUMS:" => Section::SpecChecksums,
                "EXTERNAL SOURCES:" => Section::ExternalSources,
                "CHECKOUT OPTIONS:" => Section::CheckoutOptions,
                "COCOAPODS PLUGINS:" => Section::CocoaPodsPlugins,
                "COCOAPODS PLUGINS: {}" | "DEPENDENCIES:" => Section::Other,
                _ if trimmed.starts_with("PODFILE CHECKSUM:")
                    || trimmed.starts_with("COCOAPODS:") =>
                {
                    Section::Other
                }
                _ => return None,
            };
            continue;
        }
        match section {
            Section::Pods => match indent {
                2 => {
                    let (name, version) = parse_pod_spec(trimmed)?;
                    pods.push((name, version, BTreeSet::new()));
                }
                4 => {
                    let dep = parse_pod_dep_name(trimmed)?;
                    pods.last_mut()?.2.insert(dep.to_owned());
                }
                _ => return None,
            },
            Section::SpecRepos => match indent {
                2 => {
                    let repo = unquote_lock_scalar(trimmed.strip_suffix(':')?);
                    if repo.is_empty() {
                        return None;
                    }
                    current_repo = Some(repo.to_owned());
                }
                4 => {
                    let repo = current_repo.as_ref()?;
                    let pod = unquote_lock_scalar(trimmed.strip_prefix("- ")?);
                    if pod.is_empty() {
                        return None;
                    }
                    if repos.get(pod).is_some_and(|prev| prev != repo) {
                        return None;
                    }
                    repos.insert(pod.to_owned(), repo.clone());
                }
                _ => return None,
            },
            Section::ExternalSources | Section::CheckoutOptions => match indent {
                2 => {
                    let pod = unquote_lock_scalar(trimmed.strip_suffix(':')?);
                    if pod.is_empty() {
                        return None;
                    }
                    current_ext_pod = Some(pod.to_owned());
                }
                4 => {
                    let pod = current_ext_pod.as_ref()?;
                    let (k, v) = trimmed.split_once(": ")?;
                    let (key, val) = (unquote_lock_scalar(k), unquote_lock_scalar(v));
                    if val.is_empty() {
                        return None;
                    }
                    let &(_, field, sep, is_pin) =
                        POD_EXT_FIELDS.iter().find(|&&(k, _, _, _)| k == key)?;
                    let entry = ext_sources.entry(pod.clone()).or_default();
                    let dst = if is_pin {
                        &mut entry.pins
                    } else {
                        &mut entry.sources
                    };
                    insert_field(dst, field, format!("{field}{sep}{val}"))?;
                }
                _ => return None,
            },
            Section::SpecChecksums if indent == 2 => {
                let (pod, hash) = split_nonempty_kv(trimmed)?;
                if checksums.get(pod).is_some_and(|prev| prev != hash) {
                    return None;
                }
                checksums.insert(pod.to_owned(), hash.to_owned());
            }
            Section::CocoaPodsPlugins if indent == 2 => {
                let (plugin, version) = split_nonempty_kv(trimmed)?;
                plugins.push((plugin.to_owned(), version.to_owned()));
            }
            Section::Other => {}
            _ => return None,
        }
    }
    if !saw_pods {
        return None;
    }
    let exact_names: BTreeSet<String> = pods.iter().map(|(n, _, _)| n.clone()).collect();
    let pod_roots: BTreeSet<String> = pods
        .iter()
        .map(|(n, _, _)| n.split('/').next().unwrap_or(n).to_owned())
        .collect();
    let normalize_key = |key: String| {
        if exact_names.contains(&key) {
            key
        } else {
            let root = key.split('/').next().unwrap_or(&key);
            if pod_roots.contains(root) {
                root.to_owned()
            } else {
                key
            }
        }
    };
    let mut normalized_ext: BTreeMap<String, PodExternal> = BTreeMap::new();
    for (key, ext) in ext_sources {
        let dst = normalized_ext.entry(normalize_key(key)).or_default();
        for (field, val) in ext.sources {
            insert_field(&mut dst.sources, field, val)?;
        }
        for (field, val) in ext.pins {
            insert_field(&mut dst.pins, field, val)?;
        }
    }
    let mut normalized_checksums: BTreeMap<String, String> = BTreeMap::new();
    for (key, hash) in checksums {
        let target = normalize_key(key);
        if normalized_checksums
            .get(&target)
            .is_some_and(|prev| prev != &hash)
        {
            return None;
        }
        normalized_checksums.insert(target, hash);
    }
    let format_pod_meta =
        |ext: Option<&PodExternal>, spec_hash: Option<String>, fallback_source: Option<String>| {
            let source = ext
                .and_then(|e| join_nonempty(e.sources.values(), " "))
                .or(fallback_source);
            let ext_pins = ext.and_then(|e| join_nonempty(e.pins.values(), ", "));
            let checksum = match (spec_hash, ext_pins) {
                (Some(h), Some(pins)) => Some(format!("{h} ({pins})")),
                (h, pins) => h.or(pins),
            };
            (source, checksum)
        };
    let mut attached_ext: BTreeSet<String> = BTreeSet::new();
    let mut attached_checksums: BTreeSet<String> = BTreeSet::new();
    let mut packages = BTreeMap::new();
    for (name, version, deps) in pods {
        let root = name.split('/').next().unwrap_or(&name);
        let ext = normalized_ext
            .get(&name)
            .inspect(|_| {
                attached_ext.insert(name.clone());
            })
            .or_else(|| {
                normalized_ext.get(root).inspect(|_| {
                    attached_ext.insert(root.to_owned());
                })
            });
        let spec_hash = normalized_checksums
            .get(&name)
            .inspect(|_| {
                attached_checksums.insert(name.clone());
            })
            .or_else(|| {
                normalized_checksums.get(root).inspect(|_| {
                    attached_checksums.insert(root.to_owned());
                })
            })
            .cloned();
        let (source, checksum) = format_pod_meta(ext, spec_hash, repos.get(root).cloned());
        insert_merged(&mut packages, name, version, source, checksum, deps)?;
    }
    let orphan_keys: BTreeSet<String> = normalized_ext
        .keys()
        .filter(|k| !attached_ext.contains(*k))
        .chain(
            normalized_checksums
                .keys()
                .filter(|k| !attached_checksums.contains(*k)),
        )
        .cloned()
        .collect();
    for key in orphan_keys {
        let (source, checksum) = format_pod_meta(
            normalized_ext.get(&key),
            normalized_checksums.get(&key).cloned(),
            None,
        );
        insert_merged(
            &mut packages,
            format!("external:{key}"),
            "external".to_owned(),
            source,
            checksum,
            BTreeSet::new(),
        )?;
    }
    for (plugin, version) in plugins {
        insert_merged(
            &mut packages,
            format!("plugin:{plugin}"),
            version,
            None,
            None,
            BTreeSet::new(),
        )?;
    }
    Some(packages)
}

fn only_keys(obj: &serde_json::Map<String, serde_json::Value>, allowed: &[&str]) -> Option<()> {
    obj.keys()
        .all(|k| allowed.contains(&k.as_str()))
        .then_some(())
}

fn json_str_set<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<BTreeSet<&'a str>> {
    let mut set = BTreeSet::new();
    if let Some(val) = obj.get(key) {
        for item in val.as_array()? {
            let s = item.as_str()?;
            if !s.is_empty() {
                set.insert(s);
            }
        }
    }
    Some(set)
}

/// The locked packages of a .NET NuGet `packages.lock.json`.
fn nuget_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    root_obj.get("version")?.as_u64()?;
    let tfms = root_obj.get("dependencies")?.as_object()?;
    let mut packages = BTreeMap::new();
    for tfm_val in tfms.values() {
        for (name, pkg_val) in tfm_val.as_object()? {
            let pkg = pkg_val.as_object()?;
            let pkg_type = obj_str(pkg, "type")?;
            let resolved = match pkg.get("resolved") {
                Some(v) => {
                    let s = v.as_str()?;
                    (!s.is_empty()).then_some(s)
                }
                None => None,
            };
            let (version, source) = match resolved {
                Some(ver) => (
                    ver.to_owned(),
                    (pkg_type == "Project").then(|| "project".to_owned()),
                ),
                None if pkg_type == "Project" => ("project".to_owned(), Some("project".to_owned())),
                None => return None,
            };
            let checksum = match pkg.get("contentHash") {
                Some(v) => {
                    let s = v.as_str()?;
                    (!s.is_empty()).then(|| s.to_owned())
                }
                None => None,
            };
            let deps = match pkg.get("dependencies") {
                Some(v) => v.as_object()?.keys().cloned().collect(),
                None => BTreeSet::new(),
            };
            insert_merged(&mut packages, name.clone(), version, source, checksum, deps)?;
        }
    }
    Some(packages)
}

/// Everything in a `packages.lock.json` outside the modeled package fields:
/// top-level `"version"` and unknown top-level keys, plus per-package `"type"`,
/// `"requested"`, and unknown fields on kept `(tfm, name, resolved, contentHash)`
/// entries (including `contentHash` in the entry identity so checksum tampering
/// is always flagged rather than hidden as an unmodeled change).
fn nuget_unmodeled(text: &str) -> Option<Unmodeled> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    root_obj.get("version")?.as_u64()?;
    let tfms = root_obj.get("dependencies")?.as_object()?;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in root_obj {
        if key != "dependencies" {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    for (tfm, tfm_val) in tfms {
        for (name, pkg_val) in tfm_val.as_object()? {
            let mut rest = pkg_val.as_object()?.clone();
            let resolved = rest
                .remove("resolved")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let content_hash = rest
                .remove("contentHash")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            rest.remove("dependencies");
            unmodeled.entries.insert(
                format!("{tfm}:{name} {resolved} {content_hash}"),
                serde_json::Value::Object(rest),
            );
        }
    }
    Some(unmodeled)
}

/// The locked packages of a Python Pipenv `Pipfile.lock`.
fn pipfile_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    only_keys(root_obj, &["_meta", "default", "develop"])?;
    let meta = root_obj.get("_meta")?.as_object()?;
    only_keys(meta, &["pipfile-spec", "hash", "requires", "sources"])?;
    meta.get("pipfile-spec")?.as_u64()?;
    if let Some(hash_val) = meta.get("hash") {
        hash_val.as_object()?;
    }
    let default_map = root_obj.get("default")?.as_object()?;
    let mut packages = BTreeMap::new();
    let mut sources_map: BTreeMap<&str, String> = BTreeMap::new();
    let mut default_source: Option<String> = None;
    if let Some(sources_val) = meta.get("sources") {
        for src in sources_val.as_array()? {
            let obj = src.as_object()?;
            only_keys(obj, &["name", "url", "verify_ssl"])?;
            let (name, url) = (obj_nonempty(obj, "name")?, obj_nonempty(obj, "url")?);
            let verify_ssl = match obj.get("verify_ssl") {
                Some(v) => v.as_bool()?,
                None => true,
            };
            let encoded = if verify_ssl {
                url.to_owned()
            } else {
                format!("{url} (verify_ssl=false)")
            };
            if sources_map.get(name).is_some_and(|prev| prev != &encoded) {
                return None;
            }
            if default_source.is_none() {
                default_source = Some(encoded.clone());
            }
            sources_map.insert(name, encoded);
            insert_merged(
                &mut packages,
                format!("source:{name}"),
                url.to_owned(),
                Some(format!("verify_ssl={verify_ssl}")),
                None,
                BTreeSet::new(),
            )?;
        }
    }
    if let Some(req_val) = meta.get("requires") {
        for (req_key, req_ver) in req_val.as_object()? {
            let ver = req_ver.as_str()?;
            if req_key.is_empty() || ver.is_empty() {
                return None;
            }
            insert_merged(
                &mut packages,
                format!("requires:{req_key}"),
                ver.to_owned(),
                None,
                None,
                BTreeSet::new(),
            )?;
        }
    }
    let develop_map = match root_obj.get("develop") {
        Some(val) => Some(val.as_object()?),
        None => None,
    };
    fn opt_str<'a>(
        pkg: &'a serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> Option<Option<&'a str>> {
        match pkg.get(key) {
            Some(v) => {
                let s = v.as_str()?;
                Some((!s.is_empty()).then_some(s))
            }
            None => Some(None),
        }
    }
    const PKG_KEYS: &[&str] = &[
        "version",
        "hashes",
        "index",
        "git",
        "hg",
        "svn",
        "bzr",
        "uri",
        "file",
        "path",
        "ref",
        "subdirectory",
        "editable",
        "markers",
        "extras",
    ];
    for (scope, map) in [("default", Some(default_map)), ("develop", develop_map)] {
        let Some(map) = map else {
            continue;
        };
        for (name, pkg_val) in map {
            let pkg = pkg_val.as_object()?;
            only_keys(pkg, PKG_KEYS)?;
            let git_ref = opt_str(pkg, "ref")?;
            let index = opt_str(pkg, "index")?;
            let git = opt_str(pkg, "git")?;
            let hg = opt_str(pkg, "hg")?;
            let svn = opt_str(pkg, "svn")?;
            let bzr = opt_str(pkg, "bzr")?;
            let uri = opt_str(pkg, "uri")?;
            let file = opt_str(pkg, "file")?;
            let path = opt_str(pkg, "path")?;
            let subdirectory = opt_str(pkg, "subdirectory")?;
            let markers = opt_str(pkg, "markers")?;
            let editable = match pkg.get("editable") {
                Some(v) => Some(v.as_bool()?),
                None => None,
            };
            let version_raw = opt_str(pkg, "version")?;
            let version = if let Some(ver) = version_raw {
                let v = ver.strip_prefix("==").unwrap_or(ver).trim();
                if v.is_empty() {
                    return None;
                }
                v.to_owned()
            } else if let Some(r) = git_ref {
                short_rev(r).to_owned()
            } else if path.is_some() || file.is_some() {
                "local".to_owned()
            } else if uri.is_some() {
                "uri".to_owned()
            } else if git.is_some() || hg.is_some() || svn.is_some() || bzr.is_some() {
                "vcs".to_owned()
            } else {
                return None;
            };

            let mut src_parts: Vec<String> = Vec::new();
            if let Some(idx) = index {
                src_parts.push(
                    sources_map
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| format!("index:{idx}")),
                );
            }
            for (prefix, val) in [
                ("git", git),
                ("hg", hg),
                ("svn", svn),
                ("bzr", bzr),
                ("uri", uri),
                ("file", file),
                ("path", path),
            ] {
                if let Some(v) = val {
                    src_parts.push(format!("{prefix}:{v}"));
                }
            }
            // Attach default `_meta.sources[0]` to registry packages lacking explicit `"index"`.
            if src_parts.is_empty()
                && version_raw.is_some()
                && let Some(def) = &default_source
            {
                src_parts.push(def.clone());
            }
            if let Some(sub) = subdirectory {
                src_parts.push(format!("subdir:{sub}"));
            }
            if editable == Some(true) {
                src_parts.push("editable=true".to_owned());
            }
            if let Some(joined) = join_nonempty(json_str_set(pkg, "extras")?, ",") {
                src_parts.push(format!("extras={joined}"));
            }
            if let Some(m) = markers {
                src_parts.push(format!("markers={m}"));
            }
            let source = Some(if src_parts.is_empty() {
                format!("[{scope}]")
            } else {
                format!("{} [{scope}]", src_parts.join(" "))
            });

            let mut checksum_parts: Vec<String> = Vec::new();
            if let Some(joined) = join_nonempty(json_str_set(pkg, "hashes")?, ", ") {
                checksum_parts.push(joined);
            }
            if let Some(r) = git_ref {
                checksum_parts.push(if checksum_parts.is_empty() {
                    r.to_owned()
                } else {
                    format!("ref:{r}")
                });
            }
            insert_merged(
                &mut packages,
                name.clone(),
                version,
                source,
                join_nonempty(checksum_parts, " ; "),
                BTreeSet::new(),
            )?;
        }
    }
    Some(packages)
}

/// Extract the leading package name from a PEP 508 or Conda requirement string
/// such as `urllib3[socks]>=1.21; python_version >= '3.8'` or `python >=3.12`.
fn pep508_dep_name(spec: &str) -> Option<&str> {
    let s = spec.trim();
    let end = s
        .find(|c: char| {
            c.is_whitespace()
                || matches!(c, '[' | ';' | '(' | '<' | '>' | '=' | '!' | '~' | '@' | ',')
        })
        .unwrap_or(s.len());
    let name = s[..end].trim();
    (!name.is_empty()).then_some(name)
}

fn deno_dep_name(raw: &str) -> Option<String> {
    let s = raw
        .strip_prefix("jsr:")
        .or_else(|| raw.strip_prefix("npm:"))
        .unwrap_or(raw)
        .trim();
    if s.is_empty() {
        return None;
    }
    let name = split_npm_descriptor(s).map_or(s, |(n, _)| n);
    (!name.is_empty()).then(|| name.to_owned())
}

fn parse_deno_pkg_key(key: &str) -> Option<(String, String)> {
    let (name, raw_ver) = split_npm_descriptor(key)?;
    let version = raw_ver.split('_').next().unwrap_or(raw_ver);
    (!name.is_empty() && !version.is_empty()).then(|| (name.to_owned(), version.to_owned()))
}

fn deno_extract_deps(obj: &serde_json::Map<String, serde_json::Value>) -> Option<BTreeSet<String>> {
    let mut deps = BTreeSet::new();
    for field in [
        "dependencies",
        "optionalDependencies",
        "peerDependencies",
        "optionalPeers",
    ] {
        let Some(val) = obj.get(field) else {
            continue;
        };
        match val {
            serde_json::Value::Array(items) => {
                for item in items {
                    let s = item.as_str()?;
                    if let Some(dep) = deno_dep_name(s) {
                        deps.insert(dep);
                    }
                }
            }
            serde_json::Value::Object(map) => {
                for k in map.keys() {
                    if let Some(dep) = deno_dep_name(k) {
                        deps.insert(dep);
                    }
                }
            }
            _ => return None,
        }
    }
    Some(deps)
}

fn deno_registry_maps(
    root: &serde_json::Map<String, serde_json::Value>,
) -> Option<Vec<(&'static str, &serde_json::Map<String, serde_json::Value>)>> {
    let version = obj_str(root, "version")?;
    if !matches!(version, "3" | "4" | "5") {
        return None;
    }
    let mut maps = Vec::new();
    for (reg, container) in [
        ("jsr", root.get("jsr")),
        ("npm", root.get("npm")),
        (
            "jsr",
            root.get("packages")
                .and_then(serde_json::Value::as_object)
                .and_then(|p| p.get("jsr")),
        ),
        (
            "npm",
            root.get("packages")
                .and_then(serde_json::Value::as_object)
                .and_then(|p| p.get("npm")),
        ),
    ] {
        if let Some(val) = container {
            maps.push((reg, val.as_object()?));
        }
    }
    if let Some(pkgs_val) = root.get("packages") {
        pkgs_val.as_object()?;
    }
    Some(maps)
}

/// The locked packages and remote modules of a Deno `deno.lock` (v3, v4, v5).
fn deno_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    let maps = deno_registry_maps(root_obj)?;
    let mut packages = BTreeMap::new();
    for (reg, entries) in maps {
        for (pkg_key, val) in entries {
            let obj = val.as_object()?;
            let (name, version) = parse_deno_pkg_key(pkg_key)?;
            let checksum = match obj.get("integrity") {
                Some(v) => {
                    let s = v.as_str()?;
                    (!s.is_empty()).then(|| s.to_owned())
                }
                None => None,
            };
            let source = match obj.get("tarball") {
                Some(v) => {
                    let s = v.as_str()?;
                    if s.is_empty() {
                        Some(reg.to_owned())
                    } else {
                        Some(format!("{reg}:{s}"))
                    }
                }
                None => Some(reg.to_owned()),
            };
            let deps = deno_extract_deps(obj)?;
            insert_merged(&mut packages, name, version, source, checksum, deps)?;
        }
    }
    if let Some(remote_val) = root_obj.get("remote") {
        for (url, hash_val) in remote_val.as_object()? {
            let hash = hash_val.as_str()?;
            if url.is_empty() || hash.is_empty() {
                return None;
            }
            insert_merged(
                &mut packages,
                url.clone(),
                "remote".to_owned(),
                Some("remote".to_owned()),
                Some(hash.to_owned()),
                BTreeSet::new(),
            )?;
        }
    }
    Some(packages)
}

/// Everything in a `deno.lock` outside the modeled packages: `"version"`,
/// `"workspace"`, `"redirects"`, unknown top-level keys, per-package unmodeled
/// fields (`scripts`, `bin`, `os`, `cpu`, etc.), and `"specifiers"` attached to
/// kept package versions (or unresolvable specifiers in `fixed`).
fn deno_unmodeled(text: &str) -> Option<Unmodeled> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    let maps = deno_registry_maps(root_obj)?;
    let mut unmodeled = Unmodeled::default();
    let mut locked_ids: BTreeSet<String> = BTreeSet::new();

    for (key, value) in root_obj {
        if !matches!(
            key.as_str(),
            "jsr" | "npm" | "remote" | "specifiers" | "packages"
        ) {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    if let Some(pkgs_obj) = root_obj
        .get("packages")
        .and_then(serde_json::Value::as_object)
    {
        for (k, v) in pkgs_obj {
            if !matches!(k.as_str(), "jsr" | "npm" | "specifiers") {
                unmodeled.fixed.insert(format!("packages.{k}"), v.clone());
            }
        }
    }

    for (reg, entries) in maps {
        for (pkg_key, val) in entries {
            let (name, version) = parse_deno_pkg_key(pkg_key)?;
            let id = format!("{reg}:{name}@{version}");
            locked_ids.insert(id.clone());
            let mut rest = val.as_object()?.clone();
            for field in [
                "integrity",
                "tarball",
                "dependencies",
                "optionalDependencies",
                "peerDependencies",
                "optionalPeers",
            ] {
                rest.remove(field);
            }
            unmodeled
                .entries
                .insert(format!("{reg}:{pkg_key}"), rest.into());
        }
    }

    let mut spec_by_id: BTreeMap<String, BTreeSet<String>> = locked_ids
        .iter()
        .map(|id| (id.clone(), BTreeSet::new()))
        .collect();
    let mut spec_sources = Vec::new();
    if let Some(val) = root_obj.get("specifiers") {
        spec_sources.push(("specifiers", val.as_object()?));
    }
    if let Some(val) = root_obj
        .get("packages")
        .and_then(serde_json::Value::as_object)
        .and_then(|p| p.get("specifiers"))
    {
        spec_sources.push(("packages.specifiers", val.as_object()?));
    }
    for (prefix, spec_map) in spec_sources {
        for (spec_key, spec_val) in spec_map {
            let Some(val_str_s) = spec_val.as_str() else {
                unmodeled
                    .fixed
                    .insert(format!("{prefix}.{spec_key}"), spec_val.clone());
                continue;
            };
            let target = if let Some((reg, rest)) = val_str_s
                .strip_prefix("jsr:")
                .map(|r| ("jsr", r))
                .or_else(|| val_str_s.strip_prefix("npm:").map(|r| ("npm", r)))
            {
                parse_deno_pkg_key(rest).map(|(n, v)| format!("{reg}:{n}@{v}"))
            } else if let Some((reg, rest)) = spec_key
                .strip_prefix("jsr:")
                .map(|r| ("jsr", r))
                .or_else(|| spec_key.strip_prefix("npm:").map(|r| ("npm", r)))
            {
                let name = split_npm_descriptor(rest).map_or(rest, |(n, _)| n);
                let ver = val_str_s.split('_').next().unwrap_or(val_str_s);
                (!name.is_empty() && !ver.is_empty()).then(|| format!("{reg}:{name}@{ver}"))
            } else {
                None
            };
            if let Some(id) = target
                && let Some(bucket) = spec_by_id.get_mut(&id)
            {
                bucket.insert(format!("{spec_key}={val_str_s}"));
            } else {
                unmodeled
                    .fixed
                    .insert(format!("{prefix}.{spec_key}"), spec_val.clone());
            }
        }
    }
    for (id, specs) in spec_by_id {
        let list: Vec<serde_json::Value> =
            specs.into_iter().map(serde_json::Value::String).collect();
        unmodeled
            .entries
            .insert(format!("spec:{id}"), serde_json::Value::Array(list));
    }
    Some(unmodeled)
}

fn pdm_pkg_source(obj: &serde_json::Map<String, serde_json::Value>) -> Option<Option<String>> {
    let mut parts = Vec::new();
    for key in [
        "git",
        "hg",
        "svn",
        "bzr",
        "url",
        "path",
        "subdirectory",
        "ref",
        "marker",
    ] {
        if let Some(val) = obj.get(key) {
            let s = val.as_str()?;
            if !s.is_empty() {
                parts.push(format!("{key}={s}"));
            }
        }
    }
    if let Some(val) = obj.get("editable")
        && val.as_bool()?
    {
        parts.push("editable=true".to_owned());
    }
    Some(join_nonempty(parts, ", "))
}

fn pdm_collect_file_hashes(val: &serde_json::Value, hashes: &mut BTreeSet<String>) -> Option<()> {
    for entry in val.as_array()? {
        let obj = entry.as_object()?;
        if let Some(h) = obj.get("hash") {
            let s = h.as_str()?;
            if !s.is_empty() {
                hashes.insert(s.to_owned());
            }
        }
        if let Some(u) = obj.get("url") {
            let s = u.as_str()?;
            if !s.is_empty() {
                hashes.insert(format!("url={s}"));
            }
        }
    }
    Some(())
}

/// The locked packages of a Python PDM `pdm.lock`.
fn pdm_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let doc: serde_json::Value = toml_edit::de::from_str(text).ok()?;
    let root = doc.as_object()?;
    let meta = match root.get("metadata") {
        Some(v) => Some(v.as_object()?),
        None => None,
    };
    let pkgs_val = match root.get("package") {
        Some(v) => Some(v.as_array()?),
        None => None,
    };
    if pkgs_val.is_none_or(Vec::is_empty) {
        let m = meta?;
        if !m.contains_key("lock_version")
            && !m.contains_key("content_hash")
            && !m.contains_key("files")
        {
            return None;
        }
    }
    let meta_files = match meta.and_then(|m| m.get("files")) {
        Some(v) => Some(v.as_object()?),
        None => None,
    };
    let mut packages = BTreeMap::new();
    for pkg_val in pkgs_val.into_iter().flatten() {
        let obj = pkg_val.as_object()?;
        let name = obj_nonempty(obj, "name")?.to_owned();
        let revision = match obj.get("revision") {
            Some(v) => {
                let s = v.as_str()?;
                (!s.is_empty()).then(|| s.to_owned())
            }
            None => None,
        };
        let version = match obj.get("version") {
            Some(v) => {
                let s = v.as_str()?;
                if s.is_empty() {
                    return None;
                }
                s.to_owned()
            }
            None => short_rev(revision.as_deref()?).to_owned(),
        };
        let source = pdm_pkg_source(obj)?;
        let mut hashes = BTreeSet::new();
        if let Some(files_val) = obj.get("files") {
            pdm_collect_file_hashes(files_val, &mut hashes)?;
        }
        if hashes.is_empty()
            && let Some(mf) = meta_files
            && let Some(legacy_files) = mf
                .get(&format!("{name} {version}"))
                .or_else(|| mf.get(&name))
        {
            pdm_collect_file_hashes(legacy_files, &mut hashes)?;
        }
        if let Some(rev) = revision {
            hashes.insert(format!("rev:{rev}"));
        }
        let mut deps = BTreeSet::new();
        if let Some(deps_val) = obj.get("dependencies") {
            for dep in deps_val.as_array()? {
                if let Some(dep_name) = pep508_dep_name(dep.as_str()?) {
                    deps.insert(dep_name.to_owned());
                }
            }
        }
        insert_merged(
            &mut packages,
            name,
            version,
            source,
            join_nonempty(hashes, ", "),
            deps,
        )?;
    }
    Some(packages)
}

/// Everything in a `pdm.lock` outside the modeled package fields: `[metadata]`
/// settings (`lock_version`, `groups`, `strategy`, `cross_platform`,
/// `static_urls`, etc. — excluding `content_hash` and matched legacy `files`),
/// unknown top-level tables, and per-package unmodeled fields on kept versions.
fn pdm_unmodeled(text: &str) -> Option<Unmodeled> {
    let doc: serde_json::Value = toml_edit::de::from_str(text).ok()?;
    let root = doc.as_object()?;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in root {
        if !matches!(key.as_str(), "package" | "metadata") {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    let mut pkg_keys: BTreeSet<String> = BTreeSet::new();
    if let Some(pkgs_val) = root.get("package") {
        for pkg_val in pkgs_val.as_array()? {
            let mut rest = pkg_val.as_object()?.clone();
            let name = obj_nonempty(&rest, "name")?.to_owned();
            let revision = obj_nonempty(&rest, "revision").map(str::to_owned);
            let version = match rest.get("version") {
                Some(v) => v.as_str()?.to_owned(),
                None => short_rev(revision.as_deref()?).to_owned(),
            };
            let source = pdm_pkg_source(&rest)?.unwrap_or_default();
            pkg_keys.insert(format!("{name} {version}"));
            pkg_keys.insert(name.clone());
            for field in [
                "name",
                "version",
                "summary",
                "dependencies",
                "files",
                "git",
                "hg",
                "svn",
                "bzr",
                "url",
                "path",
                "subdirectory",
                "ref",
                "revision",
                "editable",
                "marker",
            ] {
                rest.remove(field);
            }
            let entry_key = format!("{name} {version} {source}");
            let extra = serde_json::Value::Object(rest);
            if unmodeled
                .entries
                .get(&entry_key)
                .is_some_and(|prev| prev != &extra)
            {
                return None;
            }
            unmodeled.entries.insert(entry_key, extra);
        }
    }
    if let Some(meta_val) = root.get("metadata") {
        for (k, v) in meta_val.as_object()? {
            if k == "content_hash" {
                continue;
            }
            if k == "files" {
                for (fk, fv) in v.as_object()? {
                    if !pkg_keys.contains(fk) {
                        unmodeled
                            .fixed
                            .insert(format!("metadata.files.{fk}"), fv.clone());
                    }
                }
                continue;
            }
            unmodeled.fixed.insert(format!("metadata.{k}"), v.clone());
        }
    }
    Some(unmodeled)
}

#[derive(Default)]
struct PixiPackage {
    kind: &'static str,
    raw_url: String,
    explicit_url: Option<String>,
    name: Option<String>,
    version: Option<String>,
    sha256: Option<String>,
    md5: Option<String>,
    deps: BTreeSet<String>,
    extra_lines: Vec<String>,
}

struct PixiDoc {
    fixed: BTreeMap<String, String>,
    env_refs: Vec<(String, String, &'static str, String)>,
    packages: Vec<PixiPackage>,
}

fn url_origin(url: &str) -> &str {
    if let Some(scheme_end) = url.find("://") {
        let after = &url[scheme_end + 3..];
        match after.find('/') {
            Some(slash) => &url[..scheme_end + 3 + slash],
            None => url,
        }
    } else {
        url
    }
}

fn strip_url_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Parse a Conda package URL `https://.../channel/subdir/name-ver-build.conda`
/// into `(name, version, channel, subdir, filename)`.
fn parse_conda_url(url: &str) -> Option<(String, String, String, String, String)> {
    let clean = strip_url_query(url);
    let (dir, filename) = clean.rsplit_once('/')?;
    let stem = filename
        .strip_suffix(".conda")
        .or_else(|| filename.strip_suffix(".tar.bz2"))?;
    let (name_ver, build) = stem.rsplit_once('-')?;
    let (name, version) = name_ver.rsplit_once('-')?;
    if name.is_empty() || version.is_empty() || build.is_empty() {
        return None;
    }
    let (channel, subdir) = match dir.rsplit_once('/') {
        Some((ch, sub)) if !ch.is_empty() && !sub.is_empty() => (ch, sub),
        _ => (dir, "noarch"),
    };
    Some((
        name.to_owned(),
        version.to_owned(),
        channel.to_owned(),
        subdir.to_owned(),
        filename.to_owned(),
    ))
}

/// Parse a PyPI wheel/sdist URL into `(name, version)` when explicit `name:` / `version:`
/// fields are omitted.
fn parse_pypi_url_name_version(url: &str) -> Option<(String, String)> {
    let clean = strip_url_query(url);
    let filename = clean.rsplit('/').next().unwrap_or(clean);
    if let Some(stem) = filename.strip_suffix(".whl") {
        let mut parts = stem.split('-');
        let name = parts.next()?;
        let version = parts.next()?;
        // PEP 427 wheel: `{dist}-{ver}(-{build})?-{py}-{abi}-{plat}.whl` (at least 5 parts).
        if name.is_empty() || version.is_empty() || parts.count() < 3 {
            return None;
        }
        return Some((name.to_owned(), version.to_owned()));
    }
    let stem = filename
        .strip_suffix(".tar.gz")
        .or_else(|| filename.strip_suffix(".tgz"))
        .or_else(|| filename.strip_suffix(".zip"))
        .or_else(|| filename.strip_suffix(".tar.bz2"))?;
    let (name, version) = stem.rsplit_once('-')?;
    (!name.is_empty() && !version.is_empty()).then(|| (name.to_owned(), version.to_owned()))
}

fn parse_pixi_doc(text: &str) -> Option<PixiDoc> {
    #[derive(Clone, PartialEq, Eq)]
    enum Top {
        None,
        Environments,
        Packages,
        Other(String),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SubField {
        Deps,
        Other,
    }
    fn push_fixed(fixed: &mut BTreeMap<String, String>, key: &str, line: &str) {
        let entry = fixed.entry(key.to_owned()).or_default();
        entry.push_str(line);
        entry.push('\n');
    }

    let mut top = Top::None;
    let mut saw_version = false;
    let mut saw_packages = false;
    let mut fixed: BTreeMap<String, String> = BTreeMap::new();
    let mut env_refs: Vec<(String, String, &'static str, String)> = Vec::new();
    let mut packages: Vec<PixiPackage> = Vec::new();

    let mut cur_env: Option<String> = None;
    let mut in_env_packages = false;
    let mut cur_platform: Option<String> = None;

    let mut pkg_item_indent: Option<usize> = None;
    let mut cur_pkg: Option<PixiPackage> = None;
    let mut sub_field: Option<SubField> = None;

    for raw in text.lines() {
        let Some((indent, line, trimmed)) = indent_line(raw, true) else {
            continue;
        };
        if indent == 0 && !trimmed.starts_with("- ") {
            if let Some(pkg) = cur_pkg.take() {
                packages.push(pkg);
            }
            sub_field = None;
            cur_env = None;
            in_env_packages = false;
            cur_platform = None;
            pkg_item_indent = None;
            if trimmed == "packages:" {
                saw_packages = true;
                top = Top::Packages;
            } else if trimmed == "packages: []" {
                saw_packages = true;
                top = Top::None;
            } else if trimmed == "environments:" {
                top = Top::Environments;
            } else if trimmed == "environments: {}" {
                push_fixed(&mut fixed, "environments", line);
                top = Top::None;
            } else if let Some(rest) = trimmed.strip_prefix("version:") {
                let ver = unquote_lock_scalar(rest);
                if ver.is_empty() || !ver.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                saw_version = true;
                push_fixed(&mut fixed, "version", &format!("version: {ver}"));
                top = Top::None;
            } else {
                let key = trimmed.split(':').next()?.trim().to_owned();
                if key.is_empty() {
                    return None;
                }
                push_fixed(&mut fixed, &key, line);
                top = Top::Other(key);
            }
            continue;
        }
        match &top {
            Top::None => return None,
            Top::Other(key) => {
                push_fixed(&mut fixed, key, line);
            }
            Top::Environments => {
                if indent == 2 && !trimmed.starts_with("- ") && trimmed.ends_with(':') {
                    cur_env = Some(unquote_lock_scalar(trimmed.strip_suffix(':')?).to_owned());
                    in_env_packages = false;
                    cur_platform = None;
                    push_fixed(&mut fixed, "environments", line);
                } else if indent == 4 && !trimmed.starts_with("- ") {
                    in_env_packages = trimmed == "packages:";
                    cur_platform = None;
                    push_fixed(&mut fixed, "environments", line);
                } else if in_env_packages
                    && indent == 6
                    && !trimmed.starts_with("- ")
                    && trimmed.ends_with(':')
                {
                    cur_platform = Some(unquote_lock_scalar(trimmed.strip_suffix(':')?).to_owned());
                    push_fixed(&mut fixed, "environments", line);
                } else if in_env_packages
                    && let (Some(env_name), Some(platform)) = (&cur_env, &cur_platform)
                    && let Some(item) = trimmed.strip_prefix("- ")
                    && let Some((k, v)) = item.split_once(':')
                {
                    let kind = unquote_lock_scalar(k);
                    let url = unquote_lock_scalar(v);
                    if matches!(kind, "conda" | "pypi") && !url.is_empty() {
                        let kind_static = if kind == "conda" { "conda" } else { "pypi" };
                        env_refs.push((
                            env_name.clone(),
                            platform.clone(),
                            kind_static,
                            url.to_owned(),
                        ));
                    } else {
                        push_fixed(&mut fixed, "environments", line);
                    }
                } else {
                    push_fixed(&mut fixed, "environments", line);
                }
            }
            Top::Packages => {
                if pkg_item_indent.is_none() && trimmed.starts_with("- ") {
                    pkg_item_indent = Some(indent);
                }
                let item_indent = pkg_item_indent?;
                let prop_indent = item_indent + 2;
                if indent == item_indent && trimmed.starts_with("- ") {
                    if let Some(pkg) = cur_pkg.take() {
                        packages.push(pkg);
                    }
                    sub_field = None;
                    let rest = trimmed.strip_prefix("- ")?.trim();
                    let (k, v) = rest.split_once(':')?;
                    let kind = match unquote_lock_scalar(k) {
                        "conda" => "conda",
                        "pypi" => "pypi",
                        _ => return None,
                    };
                    let url = unquote_lock_scalar(v);
                    if url.is_empty() {
                        return None;
                    }
                    cur_pkg = Some(PixiPackage {
                        kind,
                        raw_url: url.to_owned(),
                        ..PixiPackage::default()
                    });
                } else if indent == prop_indent && !trimmed.starts_with("- ") {
                    let pkg = cur_pkg.as_mut()?;
                    let (k, v) = trimmed.split_once(':')?;
                    let key = unquote_lock_scalar(k);
                    let val_raw = v.trim();
                    let val = unquote_lock_scalar(val_raw);
                    sub_field = None;
                    match key {
                        "name" if !val.is_empty() => pkg.name = Some(val.to_owned()),
                        "version" if !val.is_empty() => pkg.version = Some(val.to_owned()),
                        "url" if !val.is_empty() => pkg.explicit_url = Some(val.to_owned()),
                        "sha256" if !val.is_empty() => pkg.sha256 = Some(val.to_owned()),
                        "md5" if !val.is_empty() => pkg.md5 = Some(val.to_owned()),
                        "depends" | "requires_dist" => {
                            if val_raw.is_empty() {
                                sub_field = Some(SubField::Deps);
                            } else if val_raw == "[]" {
                                // Empty inline dependency list.
                            } else if val_raw.starts_with('[') && val_raw.ends_with(']') {
                                for item in val_raw[1..val_raw.len() - 1].split(',') {
                                    let s = unquote_lock_scalar(item);
                                    if let Some(dep) = pep508_dep_name(s) {
                                        pkg.deps.insert(dep.to_owned());
                                    }
                                }
                            } else {
                                return None;
                            }
                        }
                        _ => {
                            pkg.extra_lines.push(format!("{key}: {val_raw}"));
                            if val_raw.is_empty() {
                                sub_field = Some(SubField::Other);
                            }
                        }
                    }
                } else if indent >= prop_indent && trimmed.starts_with("- ") {
                    let pkg = cur_pkg.as_mut()?;
                    match sub_field {
                        Some(SubField::Deps) => {
                            let dep_raw = unquote_lock_scalar(trimmed.strip_prefix("- ")?);
                            if let Some(dep) = pep508_dep_name(dep_raw) {
                                pkg.deps.insert(dep.to_owned());
                            }
                        }
                        Some(SubField::Other) => {
                            pkg.extra_lines.push(format!("{indent} {trimmed}"));
                        }
                        None => return None,
                    }
                } else if indent > prop_indent {
                    let pkg = cur_pkg.as_mut()?;
                    if sub_field == Some(SubField::Other) {
                        pkg.extra_lines.push(format!("{indent} {trimmed}"));
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
        }
    }
    if let Some(pkg) = cur_pkg {
        packages.push(pkg);
    }
    if !saw_version || !saw_packages {
        return None;
    }
    Some(PixiDoc {
        fixed,
        env_refs,
        packages,
    })
}

fn pixi_package_identity(pkg: &PixiPackage) -> Option<(Key, Vec<String>, String)> {
    let artifact_url = pkg.explicit_url.as_deref().unwrap_or(&pkg.raw_url);
    match pkg.kind {
        "conda" => {
            let (parsed_name, parsed_ver, channel, subdir, filename) =
                parse_conda_url(artifact_url)?;
            let name = pkg.name.clone().unwrap_or(parsed_name);
            let version = pkg.version.clone().unwrap_or(parsed_ver);
            let source = Some(format!("conda:{channel}"));
            let mut fingerprints = vec![format!("{subdir}:file={filename}")];
            if let Some(sha) = &pkg.sha256 {
                fingerprints.push(format!("{subdir}:sha256={sha}"));
            }
            if let Some(md5) = &pkg.md5 {
                fingerprints.push(format!("{subdir}:md5={md5}"));
            }
            Some(((name, version, source), fingerprints, pkg.raw_url.clone()))
        }
        "pypi" => {
            let parsed = parse_pypi_url_name_version(artifact_url)
                .or_else(|| parse_pypi_url_name_version(&pkg.raw_url));
            let name = pkg
                .name
                .clone()
                .or_else(|| parsed.as_ref().map(|(n, _)| n.clone()))?;
            let version = pkg
                .version
                .clone()
                .or_else(|| parsed.as_ref().map(|(_, v)| v.clone()))?;
            let source = Some(format!("pypi:{}", url_origin(artifact_url)));
            let mut fingerprints = vec![format!("url={artifact_url}")];
            if pkg
                .explicit_url
                .as_deref()
                .is_some_and(|u| u != pkg.raw_url)
            {
                fingerprints.push(format!("pypi={}", pkg.raw_url));
            }
            if let Some(sha) = &pkg.sha256 {
                fingerprints.push(format!("sha256={sha}"));
            }
            if let Some(md5) = &pkg.md5 {
                fingerprints.push(format!("md5={md5}"));
            }
            Some(((name, version, source), fingerprints, pkg.raw_url.clone()))
        }
        _ => None,
    }
}

/// The locked Conda and PyPI packages of a Pixi `pixi.lock`.
fn pixi_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let doc = parse_pixi_doc(text)?;
    pixi_doc_to_packages(&doc)
}

fn pixi_doc_to_packages(doc: &PixiDoc) -> Option<BTreeMap<Key, Package>> {
    struct Grouped {
        fingerprints: BTreeSet<String>,
        deps: BTreeSet<String>,
    }
    type HashSig<'a> = (Option<&'a str>, Option<&'a str>);
    let mut seen_urls: BTreeMap<(&str, &str), HashSig<'_>> = BTreeMap::new();
    let mut grouped: BTreeMap<Key, Grouped> = BTreeMap::new();
    for pkg in &doc.packages {
        let sig = (pkg.sha256.as_deref(), pkg.md5.as_deref());
        if let Some(prev) = seen_urls.insert((pkg.kind, pkg.raw_url.as_str()), sig)
            && prev != sig
        {
            return None;
        }
        let (key, fps, _) = pixi_package_identity(pkg)?;
        let entry = grouped.entry(key).or_insert_with(|| Grouped {
            fingerprints: BTreeSet::new(),
            deps: BTreeSet::new(),
        });
        entry.fingerprints.extend(fps);
        entry.deps.extend(pkg.deps.iter().cloned());
    }
    let mut packages = BTreeMap::new();
    for (key, g) in grouped {
        let (name, version, source) = key.clone();
        packages.insert(
            key,
            Package {
                name,
                version,
                source,
                checksum: join_nonempty(g.fingerprints, ", "),
                dependencies: g.deps.into_iter().collect(),
            },
        );
    }
    Some(packages)
}

/// Everything in a `pixi.lock` outside the modeled package changes: `version:`,
/// `environments:` channels/indexes/platforms/structure, kept-package
/// environment membership, and per-package unmodeled fields.
fn pixi_unmodeled(text: &str) -> Option<Unmodeled> {
    let doc = parse_pixi_doc(text)?;
    let mut unmodeled = Unmodeled::default();
    for (k, v) in doc.fixed {
        unmodeled.fixed.insert(k, serde_json::Value::String(v));
    }
    let mut url_to_id: BTreeMap<(&str, String), String> = BTreeMap::new();
    let mut entry_extras: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut entry_envs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pkg in &doc.packages {
        let ((name, version, source), _, raw_url) = pixi_package_identity(pkg)?;
        let id = format!("{name} {version} {}", source.as_deref().unwrap_or(""));
        url_to_id.insert((pkg.kind, raw_url), id.clone());
        entry_envs.entry(id.clone()).or_default();
        let extras = entry_extras.entry(id).or_default();
        extras.extend(pkg.extra_lines.iter().cloned());
    }
    let mut orphan_refs: Vec<String> = Vec::new();
    for (env_name, platform, kind, url) in doc.env_refs {
        if let Some(id) = url_to_id.get(&(kind, url.clone())) {
            entry_envs
                .entry(id.clone())
                .or_default()
                .insert(format!("{env_name}/{platform}"));
        } else {
            orphan_refs.push(format!("{env_name}/{platform}:{kind}:{url}"));
        }
    }
    if !orphan_refs.is_empty() {
        orphan_refs.sort();
        unmodeled.fixed.insert(
            "environments.orphans".to_owned(),
            serde_json::Value::String(orphan_refs.join("\n")),
        );
    }
    for (id, extras) in entry_extras {
        let envs = entry_envs.remove(&id).unwrap_or_default();
        let mut combined = serde_json::Map::new();
        combined.insert(
            "envs".to_owned(),
            serde_json::Value::Array(envs.into_iter().map(serde_json::Value::String).collect()),
        );
        combined.insert(
            "extra".to_owned(),
            serde_json::Value::Array(extras.into_iter().map(serde_json::Value::String).collect()),
        );
        unmodeled
            .entries
            .insert(id, serde_json::Value::Object(combined));
    }
    Some(unmodeled)
}

struct TerraformProvider {
    address: String,
    version: String,
    constraints: Option<String>,
    hashes: BTreeSet<String>,
}

/// Strict scanner for Terraform / OpenTofu `.terraform.lock.hcl` provider blocks.
/// Fails closed on any unrecognized top-level block, unknown attribute, or
/// duplicate provider/attribute declaration.
fn parse_terraform_lock(text: &str) -> Option<Vec<TerraformProvider>> {
    struct Scanner<'a> {
        src: &'a str,
        pos: usize,
    }
    impl<'a> Scanner<'a> {
        fn rest(&self) -> &'a str {
            &self.src[self.pos..]
        }
        fn skip_ws_and_comments(&mut self) -> Option<()> {
            loop {
                let bytes = self.src.as_bytes();
                while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
                    self.pos += 1;
                }
                let rest = self.rest();
                if rest.starts_with('#') || rest.starts_with("//") {
                    match rest.find('\n') {
                        Some(nl) => self.pos += nl + 1,
                        None => self.pos = self.src.len(),
                    }
                } else if let Some(after) = rest.strip_prefix("/*") {
                    let end = after.find("*/")?;
                    self.pos += 2 + end + 2;
                } else {
                    return Some(());
                }
            }
        }
        fn peek(&self) -> Option<u8> {
            self.src.as_bytes().get(self.pos).copied()
        }
        fn eat(&mut self, expected: u8) -> Option<()> {
            if self.peek() == Some(expected) {
                self.pos += 1;
                Some(())
            } else {
                None
            }
        }
        fn read_ident(&mut self) -> Option<&'a str> {
            let start = self.pos;
            let bytes = self.src.as_bytes();
            while self.pos < bytes.len()
                && (bytes[self.pos].is_ascii_alphanumeric()
                    || matches!(bytes[self.pos], b'_' | b'-'))
            {
                self.pos += 1;
            }
            (self.pos > start).then(|| &self.src[start..self.pos])
        }
        fn read_string(&mut self) -> Option<String> {
            self.eat(b'"')?;
            let mut out = String::new();
            let mut chars = self.rest().char_indices();
            while let Some((idx, ch)) = chars.next() {
                match ch {
                    '"' => {
                        self.pos += idx + 1;
                        return Some(out);
                    }
                    '\\' => {
                        let (_, esc) = chars.next()?;
                        match esc {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => {
                                out.push('\\');
                                out.push(other);
                            }
                        }
                    }
                    '\n' => return None,
                    other => out.push(other),
                }
            }
            None
        }
    }

    let mut sc = Scanner { src: text, pos: 0 };
    let mut providers = Vec::new();
    let mut seen_addrs = BTreeSet::new();
    loop {
        sc.skip_ws_and_comments()?;
        if sc.pos >= sc.src.len() {
            break;
        }
        if sc.read_ident()? != "provider" {
            return None;
        }
        sc.skip_ws_and_comments()?;
        let address = sc.read_string()?;
        if address.is_empty() || !seen_addrs.insert(address.clone()) {
            return None;
        }
        sc.skip_ws_and_comments()?;
        sc.eat(b'{')?;
        let mut version: Option<String> = None;
        let mut constraints: Option<String> = None;
        let mut hashes: Option<BTreeSet<String>> = None;
        loop {
            sc.skip_ws_and_comments()?;
            if sc.peek() == Some(b'}') {
                sc.pos += 1;
                break;
            }
            let attr = sc.read_ident()?;
            sc.skip_ws_and_comments()?;
            sc.eat(b'=')?;
            sc.skip_ws_and_comments()?;
            match attr {
                "version" => {
                    if version.is_some() {
                        return None;
                    }
                    let v = sc.read_string()?;
                    if v.is_empty() {
                        return None;
                    }
                    version = Some(v);
                }
                "constraints" => {
                    if constraints.is_some() {
                        return None;
                    }
                    constraints = Some(sc.read_string()?);
                }
                "hashes" => {
                    if hashes.is_some() {
                        return None;
                    }
                    sc.eat(b'[')?;
                    let mut set = BTreeSet::new();
                    loop {
                        sc.skip_ws_and_comments()?;
                        if sc.peek() == Some(b']') {
                            sc.pos += 1;
                            break;
                        }
                        if sc.peek() == Some(b',') {
                            sc.pos += 1;
                            continue;
                        }
                        let h = sc.read_string()?;
                        if h.is_empty() {
                            return None;
                        }
                        set.insert(h);
                        sc.skip_ws_and_comments()?;
                        while sc.peek() == Some(b',') {
                            sc.pos += 1;
                            sc.skip_ws_and_comments()?;
                        }
                        if sc.peek() == Some(b']') {
                            sc.pos += 1;
                            break;
                        }
                    }
                    hashes = Some(set);
                }
                _ => return None,
            }
        }
        providers.push(TerraformProvider {
            address,
            version: version?,
            constraints,
            hashes: hashes.unwrap_or_default(),
        });
    }
    (!providers.is_empty()).then_some(providers)
}

/// The locked providers of a Terraform / OpenTofu `.terraform.lock.hcl`.
fn terraform_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let providers = parse_terraform_lock(text)?;
    let mut packages = BTreeMap::new();
    for prov in providers {
        insert_merged(
            &mut packages,
            prov.address,
            prov.version,
            None,
            join_nonempty(prov.hashes, ", "),
            BTreeSet::new(),
        )?;
    }
    Some(packages)
}

/// Per-provider `constraints` on kept versions plus strict top-level/attribute
/// validation for `.terraform.lock.hcl`.
fn terraform_unmodeled(text: &str) -> Option<Unmodeled> {
    let providers = parse_terraform_lock(text)?;
    let mut unmodeled = Unmodeled::default();
    for prov in providers {
        unmodeled.entries.insert(
            format!("{} {}", prov.address, prov.version),
            serde_json::Value::String(prov.constraints.unwrap_or_default()),
        );
    }
    Some(unmodeled)
}

const CONAN_REQ_SECTIONS: &[&str] = &[
    "requires",
    "build_requires",
    "python_requires",
    "config_requires",
];

struct ConanRef<'a> {
    name: &'a str,
    version: &'a str,
    user_channel: Option<&'a str>,
    rrev: Option<&'a str>,
    timestamp: Option<&'a str>,
}

/// Parse a Conan 2 lockfile reference `name/version[@user/channel][#rrev][%timestamp]`.
fn parse_conan_ref(raw: &str) -> Option<ConanRef<'_>> {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return None;
    }
    let (without_ts, timestamp) = match s.rsplit_once('%') {
        Some((head, ts)) => {
            if ts.is_empty() || ts.contains(['/', '#', '@']) {
                return None;
            }
            (head, Some(ts))
        }
        None => (s, None),
    };
    let (without_rev, rrev) = match without_ts.rsplit_once('#') {
        Some((head, rev)) => {
            if rev.is_empty() || rev.contains(['/', '@']) {
                return None;
            }
            (head, Some(rev))
        }
        None => (without_ts, None),
    };
    let (name_ver, user_channel) = match without_rev.split_once('@') {
        Some((nv, uc)) => {
            let (user, chan) = uc.split_once('/')?;
            if user.is_empty() || chan.is_empty() || uc.contains('@') || chan.contains('/') {
                return None;
            }
            (nv, Some(uc))
        }
        None => (without_rev, None),
    };
    let (name, version) = name_ver.split_once('/')?;
    if name.is_empty() || version.is_empty() || version.contains('/') {
        return None;
    }
    Some(ConanRef {
        name,
        version,
        user_channel,
        rrev,
        timestamp,
    })
}

fn conan_source(scope: &str, user_channel: Option<&str>) -> Option<String> {
    match (scope, user_channel) {
        ("requires", None) => None,
        ("requires", Some(uc)) => Some(format!("@{uc}")),
        (scope, None) => Some(scope.to_owned()),
        (scope, Some(uc)) => Some(format!("{scope}@{uc}")),
    }
}

/// The locked requirements of a C/C++ Conan 2 `conan.lock`.
fn conan_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    obj_nonempty(root_obj, "version")?;
    let mut saw_section = false;
    let mut packages = BTreeMap::new();
    for &scope in CONAN_REQ_SECTIONS {
        let Some(val) = root_obj.get(scope) else {
            continue;
        };
        saw_section = true;
        for item in val.as_array()? {
            let parsed = parse_conan_ref(item.as_str()?)?;
            insert_merged(
                &mut packages,
                parsed.name.to_owned(),
                parsed.version.to_owned(),
                conan_source(scope, parsed.user_channel),
                parsed.rrev.map(str::to_owned),
                BTreeSet::new(),
            )?;
        }
    }
    saw_section.then_some(packages)
}

/// Everything in a Conan 2 `conan.lock` outside the modeled requirement lists:
/// `"version"`, `"overrides"`, any unknown top-level keys, and `%timestamp`
/// deltas on kept `(scope, name, version, user_channel, rrev)` entries.
fn conan_unmodeled(text: &str) -> Option<Unmodeled> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    obj_nonempty(root_obj, "version")?;
    let mut saw_section = false;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in root_obj {
        if !CONAN_REQ_SECTIONS.contains(&key.as_str()) {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    for &scope in CONAN_REQ_SECTIONS {
        let Some(val) = root_obj.get(scope) else {
            continue;
        };
        saw_section = true;
        for item in val.as_array()? {
            let parsed = parse_conan_ref(item.as_str()?)?;
            let id = format!(
                "{scope}:{}/{}@{}#{}",
                parsed.name,
                parsed.version,
                parsed.user_channel.unwrap_or(""),
                parsed.rrev.unwrap_or("")
            );
            let ts = serde_json::Value::String(parsed.timestamp.unwrap_or("").to_owned());
            if unmodeled.entries.get(&id).is_some_and(|prev| prev != &ts) {
                return None;
            }
            unmodeled.entries.insert(id, ts);
        }
    }
    saw_section.then_some(unmodeled)
}

fn renv_pkg_source(pkg: &serde_json::Map<String, serde_json::Value>) -> Option<Option<String>> {
    let str_field = |k: &str| -> Option<Option<&str>> {
        match pkg.get(k) {
            Some(v) => {
                let s = v.as_str()?;
                Some((!s.is_empty()).then_some(s))
            }
            None => Some(None),
        }
    };
    let src = str_field("Source")?;
    let repo = str_field("Repository")?;
    let remote_type = str_field("RemoteType")?;
    let remote_host = str_field("RemoteHost")?;
    let remote_user = str_field("RemoteUsername")?;
    let remote_repo = str_field("RemoteRepo")?;
    let remote_subdir = str_field("RemoteSubdir")?;
    let remote_ref = str_field("RemoteRef")?;
    let remote_url = str_field("RemoteUrl")?;
    let remote_pkg_ref = str_field("RemotePkgRef")?;
    let mut parts: Vec<String> = Vec::new();
    match (src, repo) {
        (Some(s), Some(r)) => parts.push(format!("{s}:{r}")),
        (Some(s), None) => parts.push(s.to_owned()),
        (None, Some(r)) => parts.push(format!("repo:{r}")),
        (None, None) => {}
    }
    for (label, val) in [
        ("remote", remote_type),
        ("host", remote_host),
        ("user", remote_user),
        ("repo", remote_repo),
        ("subdir", remote_subdir),
        ("ref", remote_ref),
        ("url", remote_url),
        ("pkgref", remote_pkg_ref),
    ] {
        if let Some(v) = val {
            parts.push(format!("{label}={v}"));
        }
    }
    Some(join_nonempty(parts, " "))
}

fn renv_pkg_checksum(pkg: &serde_json::Map<String, serde_json::Value>) -> Option<Option<String>> {
    let hash = match pkg.get("Hash") {
        Some(v) => {
            let s = v.as_str()?;
            (!s.is_empty()).then_some(s)
        }
        None => None,
    };
    let remote_sha = match pkg.get("RemoteSha") {
        Some(v) => {
            let s = v.as_str()?;
            (!s.is_empty()).then_some(s)
        }
        None => None,
    };
    Some(match (hash, remote_sha) {
        (Some(h), Some(sha)) => Some(format!("{h} (sha:{sha})")),
        (Some(h), None) => Some(h.to_owned()),
        (None, Some(sha)) => Some(format!("sha:{sha}")),
        (None, None) => None,
    })
}

/// The locked packages of an R `renv.lock`.
fn renv_packages(text: &str) -> Option<BTreeMap<Key, Package>> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    let r_meta = root_obj.get("R")?.as_object()?;
    obj_nonempty(r_meta, "Version")?;
    let pkgs = root_obj.get("Packages")?.as_object()?;
    let mut packages = BTreeMap::new();
    for (key, pkg_val) in pkgs {
        let pkg = pkg_val.as_object()?;
        if let Some(pkg_name_val) = pkg.get("Package") {
            let pkg_name = pkg_name_val.as_str()?;
            if pkg_name != key {
                return None;
            }
        }
        let version = obj_nonempty(pkg, "Version")?.to_owned();
        let source = renv_pkg_source(pkg)?;
        let checksum = renv_pkg_checksum(pkg)?;
        let mut deps = BTreeSet::new();
        if let Some(req_val) = pkg.get("Requirements") {
            for req in req_val.as_array()? {
                let dep = req.as_str()?;
                if !dep.is_empty() {
                    deps.insert(dep.to_owned());
                }
            }
        }
        insert_merged(&mut packages, key.clone(), version, source, checksum, deps)?;
    }
    Some(packages)
}

/// Everything in an R `renv.lock` outside the modeled package entries: `"R"`,
/// `"Bioconductor"`, `"Python"`, any unknown top-level keys, and any unmodeled
/// per-package fields on kept `(name, version, source, checksum)` entries.
fn renv_unmodeled(text: &str) -> Option<Unmodeled> {
    const MODELED_PKG_KEYS: &[&str] = &[
        "Package",
        "Version",
        "Source",
        "Repository",
        "Hash",
        "RemoteType",
        "RemoteHost",
        "RemoteUsername",
        "RemoteRepo",
        "RemoteSubdir",
        "RemoteRef",
        "RemoteSha",
        "RemoteUrl",
        "RemotePkgRef",
        "Requirements",
    ];
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let root_obj = root.as_object()?;
    let r_meta = root_obj.get("R")?.as_object()?;
    obj_nonempty(r_meta, "Version")?;
    let pkgs = root_obj.get("Packages")?.as_object()?;
    let mut unmodeled = Unmodeled::default();
    for (key, value) in root_obj {
        if key != "Packages" {
            unmodeled.fixed.insert(key.clone(), value.clone());
        }
    }
    for (key, pkg_val) in pkgs {
        let pkg = pkg_val.as_object()?;
        let version = obj_nonempty(pkg, "Version")?;
        let source = renv_pkg_source(pkg)?.unwrap_or_default();
        let checksum = renv_pkg_checksum(pkg)?.unwrap_or_default();
        let mut rest = pkg.clone();
        for &field in MODELED_PKG_KEYS {
            rest.remove(field);
        }
        unmodeled.entries.insert(
            format!("{key} {version} {source} {checksum}"),
            serde_json::Value::Object(rest),
        );
    }
    Some(unmodeled)
}

fn parse_format(format: LockFormat, text: &str) -> Option<BTreeMap<Key, Package>> {
    if text.is_empty() {
        return Some(BTreeMap::new());
    }
    match format {
        LockFormat::Cargo => packages(text),
        LockFormat::Npm => npm_packages(text),
        LockFormat::Yarn => yarn_packages(text),
        LockFormat::Pnpm => pnpm_packages(text),
        LockFormat::Bun => bun_packages(text),
        LockFormat::Uv => uv_packages(text),
        LockFormat::GoSum => gosum_packages(text),
        LockFormat::Poetry => poetry_packages(text),
        LockFormat::Gemfile => gemfile_packages(text),
        LockFormat::Composer => composer_packages(text),
        LockFormat::Flake => flake_packages(text),
        LockFormat::SwiftResolved => swift_resolved_packages(text),
        LockFormat::Mix => mix_packages(text),
        LockFormat::Pubspec => pubspec_packages(text),
        LockFormat::Gradle => gradle_packages(text),
        LockFormat::Podfile => podfile_packages(text),
        LockFormat::NuGet => nuget_packages(text),
        LockFormat::Pipfile => pipfile_packages(text),
        LockFormat::Deno => deno_packages(text),
        LockFormat::Pdm => pdm_packages(text),
        LockFormat::Pixi => pixi_packages(text),
        LockFormat::Terraform => terraform_packages(text),
        LockFormat::Conan => conan_packages(text),
        LockFormat::Renv => renv_packages(text),
    }
}

/// Project one side (`'-'` for old, `'+'` for new) of a raw hunk into `(changed, line)` pairs.
fn hunk_side<'a>(hunk: &[(char, &'a str)], side_char: char) -> Vec<(bool, &'a str)> {
    hunk.iter()
        .filter_map(|&(kind, rest)| {
            (kind == ' ' || kind == side_char).then_some((kind == side_char, rest))
        })
        .collect()
}

/// Merge one hunk's parsed `(old, new)` maps into the file totals, failing closed
/// if any touched package produced no tracked change or a changed hunk had zero effect.
fn merge_hunk_diff(
    mut hunk_old: BTreeMap<Key, Package>,
    mut hunk_new: BTreeMap<Key, Package>,
    touched: &BTreeSet<Key>,
    hunk_changed: bool,
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    for key in touched {
        if hunk_old.get(key) == hunk_new.get(key) {
            return None;
        }
    }
    let same: Vec<Key> = hunk_old
        .iter()
        .filter(|(k, v)| hunk_new.get(*k) == Some(*v))
        .map(|(k, _)| k.clone())
        .collect();
    for k in same {
        hunk_old.remove(&k);
        hunk_new.remove(&k);
    }
    if hunk_changed && hunk_old.is_empty() && hunk_new.is_empty() {
        return None;
    }
    merge_parsed(hunk_old, old_pkgs)?;
    merge_parsed(hunk_new, new_pkgs)?;
    Some(())
}

/// Extract all `key = "..."` attribute values from an inline TOML table/array line.
fn extract_toml_inline_attr(line: &str, key: &str, out: &mut BTreeSet<String>) -> usize {
    let mut count = 0;
    let mut rest = line;
    'outer: while let Some(pos) = rest.find(key) {
        let boundary_ok =
            pos == 0 || matches!(rest.as_bytes()[pos - 1], b' ' | b'\t' | b'{' | b',' | b'[');
        let after_key = &rest[pos + key.len()..];
        if boundary_ok {
            let trimmed = after_key.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                for quote in ['"', '\''] {
                    if let Some(after_q) = after_eq.strip_prefix(quote)
                        && let Some(end) = after_q.find(quote)
                        && end > 0
                    {
                        out.insert(after_q[..end].to_owned());
                        count += 1;
                        rest = &after_q[end + 1..];
                        continue 'outer;
                    }
                }
            }
        }
        rest = after_key;
    }
    count
}

fn has_toml_attr_key(line: &str, keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        let mut rest = line;
        while let Some(pos) = rest.find(key) {
            let boundary_ok =
                pos == 0 || matches!(rest.as_bytes()[pos - 1], b' ' | b'\t' | b'{' | b',' | b'[');
            let after = &rest[pos + key.len()..];
            if boundary_ok && after.trim_start().starts_with('=') {
                return true;
            }
            rest = after;
        }
        false
    })
}

/// Parse TOML `[[package]]` stanzas (including a leading fragment starting at
/// `name = ...`) from one side of a `Cargo.lock` / `uv.lock` / `poetry.lock` /
/// `pdm.lock` hunk. Fails closed if any non-blank, non-comment changed line
/// cannot be attributed to a stanza with both `name` and `version`.
fn parse_toml_hunk_side(
    format: LockFormat,
    side: &[(bool, &str)],
    out: &mut BTreeMap<Key, Package>,
    touched: &mut BTreeSet<Key>,
    artifact_urls: &mut BTreeMap<(String, String), BTreeSet<String>>,
    saw_non_meta_change: &mut bool,
) -> Option<()> {
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum TomlSection {
        #[default]
        Header,
        PackageSource,
        PackageDeps,
        PdmMetadata,
        OtherTable,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TomlArray {
        Dependencies,
        Artifacts,
    }
    #[derive(Default)]
    struct Stanza {
        saw_header: bool,
        name: Option<String>,
        version: Option<String>,
        source: Option<String>,
        hashes: BTreeSet<String>,
        urls: BTreeSet<String>,
        deps: BTreeSet<String>,
        section: TomlSection,
        in_array: Option<TomlArray>,
        source_pairs: BTreeMap<String, String>,
        header_changed: bool,
        body_changed: bool,
    }
    let flush = |stanza: Stanza,
                 out: &mut BTreeMap<Key, Package>,
                 touched: &mut BTreeSet<Key>,
                 artifact_urls: &mut BTreeMap<(String, String), BTreeSet<String>>|
     -> Option<()> {
        let any_changed = stanza.header_changed || stanza.body_changed;
        let (Some(name), Some(version)) = (stanza.name, stanza.version) else {
            return (!any_changed).then_some(());
        };
        let source = stanza.source.or_else(|| {
            join_nonempty(
                stanza
                    .source_pairs
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}")),
                ", ",
            )
        });
        if !stanza.urls.is_empty() {
            artifact_urls
                .entry((name.clone(), version.clone()))
                .or_default()
                .extend(stanza.urls);
        }
        if stanza.body_changed {
            touched.insert((name.clone(), version.clone(), source.clone()));
        }
        insert_merged(
            out,
            name,
            version,
            source,
            join_nonempty(stanza.hashes, ", "),
            stanza.deps,
        )
    };
    let mut cur = Stanza::default();
    let mut at_hunk_start = true;
    for &(changed, raw) in side {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let was_start = at_hunk_start;
        at_hunk_start = false;
        if cur.in_array.is_none() && trimmed == "[[package]]" {
            flush(std::mem::take(&mut cur), out, touched, artifact_urls)?;
            cur.saw_header = true;
            cur.header_changed = changed;
            *saw_non_meta_change |= changed;
            continue;
        }
        if let Some(arr) = cur.in_array {
            *saw_non_meta_change |= changed;
            if trimmed == "]" {
                cur.in_array = None;
                cur.body_changed |= changed;
                continue;
            }
            match arr {
                TomlArray::Dependencies => {
                    if matches!(format, LockFormat::Cargo | LockFormat::Pdm) {
                        let item = trimmed.strip_suffix(',').unwrap_or(trimmed).trim();
                        if item.len() >= 2 && item.starts_with('"') && item.ends_with('"') {
                            let inner = &item[1..item.len() - 1];
                            if format == LockFormat::Pdm {
                                if let Some(dep) = pep508_dep_name(inner) {
                                    cur.deps.insert(dep.to_owned());
                                    cur.body_changed |= changed;
                                    continue;
                                }
                            } else {
                                cur.deps.insert(inner.to_owned());
                                cur.body_changed |= changed;
                                continue;
                            }
                        }
                    } else if format == LockFormat::Uv {
                        let item = trimmed.strip_suffix(',').unwrap_or(trimmed).trim();
                        if item.starts_with('{')
                            && item.ends_with('}')
                            && !has_toml_attr_key(
                                item,
                                &[
                                    "url",
                                    "git",
                                    "path",
                                    "hash",
                                    "source",
                                    "rev",
                                    "index",
                                    "registry",
                                    "directory",
                                    "editable",
                                ],
                            )
                        {
                            let mut names = BTreeSet::new();
                            if extract_toml_inline_attr(item, "name", &mut names) == 1 {
                                cur.deps.extend(names);
                                cur.body_changed |= changed;
                                continue;
                            }
                        }
                    }
                    if changed {
                        return None;
                    }
                }
                TomlArray::Artifacts => {
                    let item = trimmed.strip_suffix(',').unwrap_or(trimmed).trim();
                    if item.starts_with('{') && item.ends_with('}') {
                        let hashes = extract_toml_inline_attr(item, "hash", &mut cur.hashes);
                        extract_toml_inline_attr(item, "url", &mut cur.urls);
                        if hashes > 0 {
                            cur.body_changed |= changed;
                            continue;
                        }
                    }
                    if changed {
                        return None;
                    }
                }
            }
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            match trimmed {
                "[package.source]" => {
                    cur.section = TomlSection::PackageSource;
                    cur.body_changed |= changed;
                    *saw_non_meta_change |= changed;
                }
                "[package.dependencies]" => {
                    cur.section = TomlSection::PackageDeps;
                    cur.body_changed |= changed;
                    *saw_non_meta_change |= changed;
                }
                "[metadata]" if format == LockFormat::Pdm => {
                    if changed {
                        return None;
                    }
                    flush(std::mem::take(&mut cur), out, touched, artifact_urls)?;
                    cur.section = TomlSection::PdmMetadata;
                }
                _ => {
                    if changed {
                        return None;
                    }
                    cur.section = TomlSection::OtherTable;
                }
            }
            continue;
        }
        match cur.section {
            TomlSection::OtherTable => {
                if changed {
                    return None;
                }
            }
            TomlSection::PdmMetadata => {
                if changed {
                    let (k, v) = trimmed.split_once('=')?;
                    let raw_v = v.trim();
                    if k.trim() != "content_hash"
                        || raw_v.len() < 2
                        || !raw_v.starts_with('"')
                        || !raw_v.ends_with('"')
                        || raw_v[1..raw_v.len() - 1].contains('"')
                    {
                        return None;
                    }
                }
            }
            TomlSection::PackageSource => {
                *saw_non_meta_change |= changed;
                if let Some((k, v)) = trimmed.split_once('=') {
                    let (key, val) = (k.trim(), unquote_lock_scalar(v));
                    if !key.is_empty() && !val.is_empty() {
                        cur.source_pairs.insert(key.to_owned(), val.to_owned());
                        cur.body_changed |= changed;
                        continue;
                    }
                }
                if changed {
                    return None;
                }
            }
            TomlSection::PackageDeps => {
                *saw_non_meta_change |= changed;
                if let Some((k, v)) = trimmed.split_once('=') {
                    let key = unquote_lock_scalar(k);
                    let raw_v = v.trim();
                    if changed && raw_v.contains('{') {
                        return None;
                    }
                    if !key.is_empty() {
                        cur.deps.insert(key.to_owned());
                        cur.body_changed |= changed;
                        continue;
                    }
                }
                if changed {
                    return None;
                }
            }
            TomlSection::Header => {
                *saw_non_meta_change |= changed;
                let Some((k, v)) = trimmed.split_once('=') else {
                    if changed {
                        return None;
                    }
                    continue;
                };
                let key = k.trim();
                let raw_val = v.trim();
                let val = unquote_lock_scalar(raw_val);
                match key {
                    "name" if !val.is_empty() => {
                        if !cur.saw_header && !was_start {
                            if changed {
                                return None;
                            }
                            continue;
                        }
                        if cur.name.is_some() {
                            return None;
                        }
                        cur.saw_header = true;
                        cur.name = Some(val.to_owned());
                        cur.body_changed |= changed;
                    }
                    "version" if !val.is_empty() => {
                        if !cur.saw_header || cur.version.is_some() {
                            if changed {
                                return None;
                            }
                            continue;
                        }
                        cur.version = Some(val.to_owned());
                        cur.body_changed |= changed;
                    }
                    "source" if !val.is_empty() => {
                        if cur.source.is_some() {
                            return None;
                        }
                        cur.source = Some(val.to_owned());
                        cur.body_changed |= changed;
                    }
                    "checksum" if !val.is_empty() => {
                        cur.hashes.insert(val.to_owned());
                        cur.body_changed |= changed;
                    }
                    "git" | "hg" | "svn" | "bzr" | "url" | "path" | "subdirectory" | "ref"
                    | "marker"
                        if format == LockFormat::Pdm && !val.is_empty() =>
                    {
                        cur.source_pairs.insert(key.to_owned(), val.to_owned());
                        cur.body_changed |= changed;
                    }
                    "revision" if format == LockFormat::Pdm && !val.is_empty() => {
                        cur.hashes.insert(format!("rev:{val}"));
                        cur.body_changed |= changed;
                    }
                    "dependencies" => {
                        if raw_val == "[" {
                            cur.in_array = Some(TomlArray::Dependencies);
                            cur.body_changed |= changed;
                        } else if raw_val == "[]" {
                            cur.body_changed |= changed;
                        } else if raw_val.starts_with('[') && raw_val.ends_with(']') {
                            if format == LockFormat::Uv {
                                if has_toml_attr_key(
                                    raw_val,
                                    &["url", "git", "path", "hash", "source", "rev"],
                                ) {
                                    if changed {
                                        return None;
                                    }
                                    continue;
                                }
                                let mut names = BTreeSet::new();
                                if extract_toml_inline_attr(raw_val, "name", &mut names) > 0 {
                                    cur.deps.extend(names);
                                    cur.body_changed |= changed;
                                } else if changed {
                                    return None;
                                }
                            } else if matches!(format, LockFormat::Cargo | LockFormat::Pdm) {
                                let inner = &raw_val[1..raw_val.len() - 1];
                                let mut parsed_any = false;
                                for part in inner.split(',') {
                                    let part = part.trim();
                                    if part.is_empty() {
                                        continue;
                                    }
                                    if part.len() >= 2
                                        && part.starts_with('"')
                                        && part.ends_with('"')
                                    {
                                        let item = &part[1..part.len() - 1];
                                        if format == LockFormat::Pdm {
                                            if let Some(dep) = pep508_dep_name(item) {
                                                cur.deps.insert(dep.to_owned());
                                                parsed_any = true;
                                            } else if changed {
                                                return None;
                                            }
                                        } else {
                                            cur.deps.insert(item.to_owned());
                                            parsed_any = true;
                                        }
                                    } else if changed {
                                        return None;
                                    }
                                }
                                if parsed_any {
                                    cur.body_changed |= changed;
                                } else if changed {
                                    return None;
                                }
                            } else if changed {
                                return None;
                            }
                        } else if changed {
                            return None;
                        }
                    }
                    "wheels" | "files"
                        if matches!(
                            format,
                            LockFormat::Uv | LockFormat::Poetry | LockFormat::Pdm
                        ) =>
                    {
                        if raw_val == "[" {
                            cur.in_array = Some(TomlArray::Artifacts);
                            cur.body_changed |= changed;
                        } else if raw_val == "[]" {
                            cur.body_changed |= changed;
                        } else if raw_val.starts_with('[') && raw_val.ends_with(']') {
                            let hashes = extract_toml_inline_attr(raw_val, "hash", &mut cur.hashes);
                            extract_toml_inline_attr(raw_val, "url", &mut cur.urls);
                            if hashes > 0 {
                                cur.body_changed |= changed;
                            } else if changed {
                                return None;
                            }
                        } else if changed {
                            return None;
                        }
                    }
                    "sdist" if format == LockFormat::Uv => {
                        if raw_val.starts_with('{') && raw_val.ends_with('}') {
                            let hashes = extract_toml_inline_attr(raw_val, "hash", &mut cur.hashes);
                            extract_toml_inline_attr(raw_val, "url", &mut cur.urls);
                            if hashes > 0 {
                                cur.body_changed |= changed;
                            } else if changed {
                                return None;
                            }
                        } else if changed {
                            return None;
                        }
                    }
                    _ => {
                        if changed {
                            return None;
                        }
                    }
                }
            }
        }
    }
    flush(cur, out, touched, artifact_urls)
}

fn compare_toml_hunks(
    format: LockFormat,
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    for hunk in hunks {
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        let mut old_urls = BTreeMap::new();
        let mut new_urls = BTreeMap::new();
        let mut saw_non_meta_change = false;
        parse_toml_hunk_side(
            format,
            &old_side,
            &mut hunk_old,
            &mut touched,
            &mut old_urls,
            &mut saw_non_meta_change,
        )?;
        parse_toml_hunk_side(
            format,
            &new_side,
            &mut hunk_new,
            &mut touched,
            &mut new_urls,
            &mut saw_non_meta_change,
        )?;
        // Fail closed if an artifact URL changed on an existing (name, version) without a checksum change.
        for nv in old_urls.keys().chain(new_urls.keys()) {
            if old_urls.get(nv) != new_urls.get(nv) {
                let old_match = hunk_old
                    .values()
                    .find(|p| p.name == nv.0 && p.version == nv.1);
                let new_match = hunk_new
                    .values()
                    .find(|p| p.name == nv.0 && p.version == nv.1);
                if let (Some(o), Some(n)) = (old_match, new_match)
                    && o.checksum == n.checksum
                {
                    return None;
                }
            }
        }
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            saw_non_meta_change,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

/// Extract brace-balanced JSON objects from one side of a hunk for JSON lockfiles
/// (`package-lock.json`, `composer.lock`, `flake.lock`, `Package.resolved`).
/// Fails closed if any non-delimiter changed line falls outside a parsed package
/// object, if a changed object is unclosed or unparseable, or if it yields no package.
fn extract_json_hunk_entries(
    format: LockFormat,
    side: &[(bool, &str)],
    out: &mut BTreeMap<Key, Package>,
    touched: &mut BTreeSet<Key>,
) -> Option<()> {
    let finish_object = |format: LockFormat,
                         key: Option<String>,
                         buf: &str,
                         obj_changed: bool,
                         out: &mut BTreeMap<Key, Package>,
                         touched: &mut BTreeSet<Key>|
     -> Option<()> {
        let obj_str = buf.trim_end_matches(',');
        if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(obj_str).is_err() {
            return (!obj_changed).then_some(());
        }
        let wrapped = match format {
            LockFormat::Npm => {
                let path = serde_json::to_string(&key?).ok()?;
                format!("{{\"packages\":{{{path}:{obj_str}}}}}")
            }
            LockFormat::Composer => format!("{{\"packages\":[{obj_str}]}}"),
            LockFormat::SwiftResolved => format!("{{\"version\":2,\"pins\":[{obj_str}]}}"),
            LockFormat::Flake => {
                let name = serde_json::to_string(&key?).ok()?;
                format!("{{\"root\":\"root\",\"version\":7,\"nodes\":{{{name}:{obj_str}}}}}")
            }
            _ => return None,
        };
        commit_parsed_block(parse_format(format, &wrapped), obj_changed, out, touched)
    };

    let mut key: Option<String> = None;
    let mut buf = String::new();
    let mut depth = 0isize;
    let mut obj_changed = false;
    for &(changed, raw) in side {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if depth == 0 {
            let opened = match format {
                LockFormat::Npm => {
                    if let Some((k, rest)) = trimmed.split_once(':')
                        && let rest_t = rest.trim()
                        && rest_t.starts_with('{')
                    {
                        let k = unquote_lock_scalar(k);
                        if k.starts_with("node_modules/") || k.contains("/node_modules/") {
                            Some((Some(k.to_owned()), rest_t))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                LockFormat::Composer | LockFormat::SwiftResolved => {
                    let starts_obj = trimmed.starts_with('{')
                        && (trimmed.len() > 1 || raw.starts_with([' ', '\t']));
                    starts_obj.then_some((None, trimmed))
                }
                LockFormat::Flake => {
                    if let Some((k, rest)) = trimmed.split_once(':')
                        && let rest_t = rest.trim()
                        && rest_t.starts_with('{')
                    {
                        let name = unquote_lock_scalar(k);
                        if !name.is_empty()
                            && !matches!(name, "nodes" | "locked" | "original" | "inputs" | "root")
                        {
                            Some((Some(name.to_owned()), rest_t))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => return None,
            };
            if let Some((obj_key, start_text)) = opened {
                key = obj_key;
                buf.clear();
                buf.push_str(start_text);
                obj_changed = changed;
                depth = json_brace_delta(start_text);
                if depth < 0 {
                    return None;
                }
                if depth == 0 {
                    finish_object(format, key.take(), &buf, obj_changed, out, touched)?;
                    buf.clear();
                    obj_changed = false;
                }
            } else if changed && !matches!(trimmed, "{" | "}" | "}," | "]" | "]," | ",") {
                return None;
            }
        } else {
            buf.push('\n');
            buf.push_str(trimmed);
            let delta = json_brace_delta(trimmed);
            let closing_only = matches!(trimmed, "}" | "},") && depth + delta <= 0;
            if !closing_only {
                obj_changed |= changed;
            }
            depth += delta;
            if depth < 0 {
                return None;
            }
            if depth == 0 {
                finish_object(format, key.take(), &buf, obj_changed, out, touched)?;
                buf.clear();
                obj_changed = false;
            }
        }
    }
    if depth > 0 && obj_changed {
        return None;
    }
    Some(())
}

fn compare_hunks_with_side(
    hunks: &[Vec<(char, &str)>],
    is_changed_line: fn(&str) -> bool,
    parse_side: impl Fn(&[(bool, &str)], &mut BTreeMap<Key, Package>, &mut BTreeSet<Key>) -> Option<()>,
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    for hunk in hunks {
        let hunk_changed = hunk.iter().any(|&(k, r)| k != ' ' && is_changed_line(r));
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        parse_side(&old_side, &mut hunk_old, &mut touched)?;
        parse_side(&new_side, &mut hunk_new, &mut touched)?;
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

fn commit_parsed_block(
    parsed: Option<BTreeMap<Key, Package>>,
    was_changed: bool,
    out: &mut BTreeMap<Key, Package>,
    touched: &mut BTreeSet<Key>,
) -> Option<()> {
    match parsed {
        Some(parsed) => {
            if was_changed {
                if parsed.is_empty() {
                    return None;
                }
                touched.extend(parsed.keys().cloned());
            }
            merge_parsed(parsed, out)
        }
        None => (!was_changed).then_some(()),
    }
}

fn compare_json_object_hunks(
    format: LockFormat,
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    compare_hunks_with_side(
        hunks,
        |r| !r.trim().is_empty(),
        |side, out, touched| extract_json_hunk_entries(format, side, out, touched),
        old_pkgs,
        new_pkgs,
    )
}

fn is_bun_single_line_entry(trimmed: &str) -> bool {
    trimmed.starts_with('"')
        && trimmed.contains(": [")
        && (trimmed.ends_with("],") || trimmed.ends_with(']'))
}

fn compare_bun_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    compare_hunks_with_side(
        hunks,
        |r| {
            let t = r.trim();
            !t.is_empty() && !t.starts_with("//")
        },
        |side, out, touched| {
            for &(changed, raw) in side {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.starts_with("//") {
                    continue;
                }
                if !is_bun_single_line_entry(trimmed) {
                    if changed && !matches!(trimmed, "{" | "}" | "},") {
                        return None;
                    }
                    continue;
                }
                let entry = trimmed.strip_suffix(',').unwrap_or(trimmed);
                let wrapped = format!("{{\"lockfileVersion\":1,\"packages\":{{{entry}}}}}");
                let clean = strip_jsonc_trailing_commas(&wrapped);
                let single_key = serde_json::from_str::<serde_json::Value>(&clean)
                    .ok()
                    .and_then(|v| v.get("packages")?.as_object().map(|m| m.len() == 1))
                    .unwrap_or(false);
                if !single_key {
                    if changed {
                        return None;
                    }
                    continue;
                }
                commit_parsed_block(bun_packages(&wrapped), changed, out, touched)?;
            }
            Some(())
        },
        old_pkgs,
        new_pkgs,
    )
}

fn compare_yarn_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    compare_hunks_with_side(
        hunks,
        |r| indent_line(r, true).is_some(),
        |side, out, touched| {
            let mut blk: Vec<&str> = Vec::new();
            let mut blk_changed = false;
            let flush = |blk: &mut Vec<&str>,
                         blk_changed: &mut bool,
                         out: &mut BTreeMap<Key, Package>,
                         touched: &mut BTreeSet<Key>|
             -> Option<()> {
                if blk.is_empty() {
                    return Some(());
                }
                let was_changed = std::mem::take(blk_changed);
                let snippet = blk.join("\n");
                blk.clear();
                commit_parsed_block(yarn_packages(&snippet), was_changed, out, touched)
            };
            for &(changed, raw) in side {
                let Some((indent, line, _)) = indent_line(raw, true) else {
                    continue;
                };
                if indent == 0 {
                    flush(&mut blk, &mut blk_changed, out, touched)?;
                    if line.trim_end().ends_with(':') {
                        blk.push(line);
                        blk_changed = changed;
                    } else if changed {
                        return None;
                    }
                } else if !blk.is_empty() {
                    blk.push(line);
                    blk_changed |= changed;
                } else if changed {
                    return None;
                }
            }
            flush(&mut blk, &mut blk_changed, out, touched)
        },
        old_pkgs,
        new_pkgs,
    )
}

fn compare_pnpm_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PnpmSection {
        Unknown,
        Packages,
        FailClosed,
    }
    compare_hunks_with_side(
        hunks,
        |r| indent_line(r, true).is_some(),
        |side, out, touched| {
            let mut section = PnpmSection::Unknown;
            let mut blk: Vec<&str> = Vec::new();
            let mut blk_changed = false;
            let flush = |blk: &mut Vec<&str>,
                         blk_changed: &mut bool,
                         out: &mut BTreeMap<Key, Package>,
                         touched: &mut BTreeSet<Key>|
             -> Option<()> {
                if blk.is_empty() {
                    return Some(());
                }
                let was_changed = std::mem::take(blk_changed);
                let snippet = format!("lockfileVersion: '9.0'\npackages:\n{}\n", blk.join("\n"));
                blk.clear();
                commit_parsed_block(pnpm_packages(&snippet), was_changed, out, touched)
            };
            for &(changed, raw) in side {
                let Some((indent, line, trimmed)) = indent_line(raw, true) else {
                    continue;
                };
                if indent == 0 {
                    flush(&mut blk, &mut blk_changed, out, touched)?;
                    if changed {
                        return None;
                    }
                    section = match trimmed {
                        "packages:" | "packages: {}" => PnpmSection::Packages,
                        _ => PnpmSection::FailClosed,
                    };
                    continue;
                }
                if section == PnpmSection::FailClosed {
                    if changed {
                        return None;
                    }
                    continue;
                }
                if indent == 2 {
                    flush(&mut blk, &mut blk_changed, out, touched)?;
                    if parse_pnpm_key(trimmed).is_some() {
                        blk.push(line);
                        blk_changed = changed;
                    } else if changed {
                        return None;
                    }
                } else if indent >= 4 {
                    if !blk.is_empty() {
                        blk.push(line);
                        blk_changed |= changed;
                    } else if changed {
                        return None;
                    }
                } else if changed {
                    return None;
                }
            }
            flush(&mut blk, &mut blk_changed, out, touched)
        },
        old_pkgs,
        new_pkgs,
    )
}

fn compare_gemfile_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GemSection {
        Unknown,
        Gem,
        Git,
        Path,
        Checksums,
        Other,
    }
    let mut old_checksums: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut new_checksums: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let parse_side = |side: &[(bool, &str)],
                      out: &mut BTreeMap<Key, Package>,
                      checksums: &mut BTreeMap<(String, String), BTreeSet<String>>,
                      touched: &mut BTreeSet<Key>|
     -> Option<()> {
        let mut section = GemSection::Unknown;
        let mut cur: Option<(String, String, BTreeSet<String>, bool)> = None;
        let flush_gem = |cur: Option<(String, String, BTreeSet<String>, bool)>,
                         out: &mut BTreeMap<Key, Package>,
                         touched: &mut BTreeSet<Key>|
         -> Option<()> {
            if let Some((name, version, deps, gem_changed)) = cur {
                if gem_changed {
                    touched.insert((name.clone(), version.clone(), None));
                }
                insert_merged(out, name, version, None, None, deps)?;
            }
            Some(())
        };
        for &(changed, raw) in side {
            let Some((indent, _, trimmed)) = indent_line(raw, false) else {
                flush_gem(cur.take(), out, touched)?;
                continue;
            };
            if indent == 0 {
                flush_gem(cur.take(), out, touched)?;
                if changed {
                    return None;
                }
                section = match trimmed {
                    "GEM" => GemSection::Gem,
                    "GIT" => GemSection::Git,
                    "PATH" => GemSection::Path,
                    "CHECKSUMS" => GemSection::Checksums,
                    _ => GemSection::Other,
                };
                continue;
            }
            if section == GemSection::Other {
                if changed {
                    return None;
                }
                continue;
            }
            if indent == 2 {
                flush_gem(cur.take(), out, touched)?;
                if matches!(section, GemSection::Checksums | GemSection::Unknown)
                    && let Some((name, version, hash)) = parse_gem_checksum_line(trimmed)
                    && hash.starts_with("sha")
                {
                    checksums
                        .entry((name, version))
                        .or_default()
                        .insert(hash.to_owned());
                    continue;
                }
                if changed {
                    // Fail closed on changed `remote:`, `revision:`, `branch:`, `tag:`, `ref:`,
                    // `specs:`, or any unrecognized indent-2 line.
                    return None;
                }
            } else if indent == 4
                && !matches!(
                    section,
                    GemSection::Checksums | GemSection::Git | GemSection::Path
                )
                && let Some((name, version)) = parse_gem_spec(trimmed)
            {
                flush_gem(cur.take(), out, touched)?;
                cur = Some((name, version, BTreeSet::new(), changed));
            } else if indent >= 6
                && !matches!(
                    section,
                    GemSection::Checksums | GemSection::Git | GemSection::Path
                )
                && let Some(dep) = trimmed.split_whitespace().next()
            {
                if let Some((_, _, deps, gem_changed)) = cur.as_mut() {
                    deps.insert(dep.to_owned());
                    *gem_changed |= changed;
                } else if changed {
                    return None;
                }
            } else if changed {
                return None;
            }
        }
        flush_gem(cur.take(), out, touched)
    };
    for hunk in hunks {
        let hunk_changed = hunk.iter().any(|&(k, r)| k != ' ' && !r.trim().is_empty());
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut hunk_old_cs = BTreeMap::new();
        let mut hunk_new_cs = BTreeMap::new();
        let mut touched = BTreeSet::new();
        parse_side(&old_side, &mut hunk_old, &mut hunk_old_cs, &mut touched)?;
        parse_side(&new_side, &mut hunk_new, &mut hunk_new_cs, &mut touched)?;
        let cs_changed = hunk_old_cs != hunk_new_cs;
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed && !cs_changed,
            old_pkgs,
            new_pkgs,
        )?;
        for (k, v) in hunk_old_cs {
            old_checksums.entry(k).or_default().extend(v);
        }
        for (k, v) in hunk_new_cs {
            new_checksums.entry(k).or_default().extend(v);
        }
    }
    let old_cs_keys: BTreeSet<(String, String)> = old_checksums.keys().cloned().collect();
    let new_cs_keys: BTreeSet<(String, String)> = new_checksums.keys().cloned().collect();
    for (checksums, other_keys, out) in [
        (old_checksums, &new_cs_keys, &mut *old_pkgs),
        (new_checksums, &old_cs_keys, &mut *new_pkgs),
    ] {
        for ((name, version), hashes) in checksums {
            let Some(joined) = join_nonempty(hashes, ", ") else {
                continue;
            };
            let mut matched = false;
            for pkg in out.values_mut() {
                if pkg.name == name && pkg.version == version {
                    pkg.checksum = Some(joined.clone());
                    matched = true;
                }
            }
            if !matched {
                // An unmatched checksum appearing on only one side (such as a deleted
                // `CHECKSUMS` entry for a gem still locked in `GEM`) must fail closed
                // rather than disguising checksum removal as a benign gem removal.
                if !other_keys.contains(&(name.clone(), version.clone())) {
                    return None;
                }
                insert_merged(out, name, version, None, Some(joined), BTreeSet::new())?;
            }
        }
    }
    Some(())
}

fn json_brace_delta(line: &str) -> isize {
    let mut delta = 0isize;
    let mut in_string = false;
    let mut escaped = false;
    for b in line.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => delta += 1,
            b'}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn split_raw_hunks<'a>(hunk_lines: &[&'a str]) -> Option<Vec<Vec<(char, &'a str)>>> {
    let mut hunks = Vec::new();
    let mut cur = Vec::new();
    let mut saw_change = false;
    for &line in hunk_lines {
        if is_hunk_line(line) {
            if combined_parents(line).is_some() {
                return None;
            }
            if !cur.is_empty() {
                hunks.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(' ') {
            cur.push((' ', rest));
        } else if let Some(rest) = line.strip_prefix('-') {
            saw_change = true;
            cur.push(('-', rest));
        } else if let Some(rest) = line.strip_prefix('+') {
            saw_change = true;
            cur.push(('+', rest));
        }
    }
    if !cur.is_empty() {
        hunks.push(cur);
    }
    saw_change.then_some(hunks)
}

fn merge_parsed(parsed: BTreeMap<Key, Package>, out: &mut BTreeMap<Key, Package>) -> Option<()> {
    for (_, pkg) in parsed {
        insert_merged(
            out,
            pkg.name,
            pkg.version,
            pkg.source,
            pkg.checksum,
            pkg.dependencies.into_iter().collect(),
        )?;
    }
    Some(())
}

fn compare_pubspec_hunks(
    hunk_lines: &[&str],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    let hunks = split_raw_hunks(hunk_lines)?;
    let flush_block = |old_lines: &mut Vec<&str>,
                       new_lines: &mut Vec<&str>,
                       changed: &mut bool,
                       old_pkgs: &mut BTreeMap<Key, Package>,
                       new_pkgs: &mut BTreeMap<Key, Package>|
     -> Option<()> {
        let was_changed = std::mem::take(changed);
        let (old_blk, new_blk) = (std::mem::take(old_lines), std::mem::take(new_lines));
        if !was_changed {
            return Some(());
        }
        for (blk, dst) in [(old_blk, old_pkgs), (new_blk, new_pkgs)] {
            if !blk.is_empty() {
                let snippet = format!("packages:\n{}\n", blk.join("\n"));
                merge_parsed(pubspec_packages(&snippet)?, dst)?;
            }
        }
        Some(())
    };
    for hunk in hunks {
        let mut in_block = false;
        let mut in_sdks = false;
        let mut blk_old: Vec<&str> = Vec::new();
        let mut blk_new: Vec<&str> = Vec::new();
        let mut blk_changed = false;
        for (kind, rest) in hunk {
            let Some((indent, line, trimmed)) = indent_line(rest, true) else {
                continue;
            };
            if indent == 0 {
                flush_block(
                    &mut blk_old,
                    &mut blk_new,
                    &mut blk_changed,
                    old_pkgs,
                    new_pkgs,
                )?;
                in_block = false;
                match trimmed {
                    "packages:" | "packages: {}" => in_sdks = false,
                    "sdks:" | "sdks: {}" if kind != ' ' => return None,
                    "sdks:" => in_sdks = true,
                    "sdks: {}" => in_sdks = false,
                    _ if kind != ' ' => return None,
                    _ => {}
                }
                continue;
            }
            if in_sdks {
                if kind != ' ' {
                    return None;
                }
                continue;
            }
            if indent == 2 {
                flush_block(
                    &mut blk_old,
                    &mut blk_new,
                    &mut blk_changed,
                    old_pkgs,
                    new_pkgs,
                )?;
                in_block = true;
            } else if !in_block {
                if kind != ' ' {
                    return None;
                }
                continue;
            }
            if kind != '+' {
                blk_old.push(line);
            }
            if kind != '-' {
                blk_new.push(line);
            }
            blk_changed |= kind != ' ';
        }
        flush_block(
            &mut blk_old,
            &mut blk_new,
            &mut blk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

fn compare_podfile_hunks(
    hunk_lines: &[&str],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HunkSection {
        Unknown,
        Pods,
        SpecChecksums,
        Ignored,
        FailClosed,
    }
    let hunks = split_raw_hunks(hunk_lines)?;
    let mut old_checksums: BTreeMap<String, String> = BTreeMap::new();
    let mut new_checksums: BTreeMap<String, String> = BTreeMap::new();
    let flush_pod = |pod: Option<(String, String, BTreeSet<String>)>,
                     out: &mut BTreeMap<Key, Package>| {
        if let Some((name, version, deps)) = pod {
            insert_merged(out, name, version, None, None, deps)?;
        }
        Some(())
    };
    for hunk in hunks {
        let mut section = HunkSection::Unknown;
        let mut old_cur: Option<(String, String, BTreeSet<String>)> = None;
        let mut new_cur: Option<(String, String, BTreeSet<String>)> = None;
        for (kind, rest) in hunk {
            let Some((indent, _, trimmed)) = indent_line(rest, true) else {
                continue;
            };
            if indent == 0 {
                flush_pod(old_cur.take(), old_pkgs)?;
                flush_pod(new_cur.take(), new_pkgs)?;
                section = match trimmed {
                    "PODS:" => HunkSection::Pods,
                    "SPEC CHECKSUMS:" => HunkSection::SpecChecksums,
                    "DEPENDENCIES:" => HunkSection::Ignored,
                    "SPEC REPOS:" | "EXTERNAL SOURCES:" | "CHECKOUT OPTIONS:" => {
                        if kind != ' ' {
                            return None;
                        }
                        HunkSection::FailClosed
                    }
                    _ if trimmed.starts_with("COCOAPODS PLUGINS:") => {
                        if kind != ' ' {
                            return None;
                        }
                        HunkSection::FailClosed
                    }
                    _ if trimmed.starts_with("PODFILE CHECKSUM:")
                        || trimmed.starts_with("COCOAPODS:") =>
                    {
                        HunkSection::Ignored
                    }
                    _ => {
                        if kind != ' ' {
                            return None;
                        }
                        HunkSection::Unknown
                    }
                };
                continue;
            }
            match section {
                HunkSection::Ignored => continue,
                HunkSection::FailClosed => {
                    if kind != ' ' {
                        return None;
                    }
                    continue;
                }
                HunkSection::Pods | HunkSection::SpecChecksums | HunkSection::Unknown => {}
            }
            if indent == 2 {
                if section != HunkSection::SpecChecksums
                    && let Some((name, version)) = parse_pod_spec(trimmed)
                {
                    if kind != '+' {
                        flush_pod(old_cur.take(), old_pkgs)?;
                        old_cur = Some((name.clone(), version.clone(), BTreeSet::new()));
                    }
                    if kind != '-' {
                        flush_pod(new_cur.take(), new_pkgs)?;
                        new_cur = Some((name, version, BTreeSet::new()));
                    }
                    continue;
                }
                if section != HunkSection::Pods
                    && let Some((pod, hash)) = split_nonempty_kv(trimmed)
                    && hash.len() == 40
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    if kind != '+' {
                        old_checksums.insert(pod.to_owned(), hash.to_owned());
                    }
                    if kind != '-' {
                        new_checksums.insert(pod.to_owned(), hash.to_owned());
                    }
                    continue;
                }
                if kind != ' ' {
                    return None;
                }
            } else if indent == 4
                && section != HunkSection::SpecChecksums
                && trimmed.starts_with("- ")
            {
                let Some(dep) = parse_pod_dep_name(trimmed) else {
                    if kind != ' ' {
                        return None;
                    }
                    continue;
                };
                for (skip, cur, req) in [('+', &mut old_cur, '-'), ('-', &mut new_cur, '+')] {
                    if kind != skip {
                        if let Some((_, _, deps)) = cur.as_mut() {
                            deps.insert(dep.to_owned());
                        } else if kind == req {
                            return None;
                        }
                    }
                }
            } else if kind != ' ' {
                return None;
            }
        }
        flush_pod(old_cur.take(), old_pkgs)?;
        flush_pod(new_cur.take(), new_pkgs)?;
    }
    let pod_matches =
        |pkg_name: &str, pod: &str| pkg_name == pod || pkg_name.split('/').next() == Some(pod);
    for (checksums, pkgs) in [
        (&old_checksums, &mut *old_pkgs),
        (&new_checksums, &mut *new_pkgs),
    ] {
        for (pod, hash) in checksums {
            for pkg in pkgs.values_mut() {
                if pod_matches(&pkg.name, pod) {
                    pkg.checksum = Some(hash.clone());
                }
            }
        }
    }
    // Fail closed if a changed SPEC CHECKSUMS entry belongs to a pod absent from PODS hunks.
    for pod in old_checksums.keys().chain(new_checksums.keys()) {
        if old_checksums.get(pod) != new_checksums.get(pod)
            && !old_pkgs.values().any(|p| pod_matches(&p.name, pod))
            && !new_pkgs.values().any(|p| pod_matches(&p.name, pod))
        {
            return None;
        }
    }
    Some(())
}

fn compare_json_map_hunks(
    format: LockFormat,
    hunk_lines: &[&str],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PipfileSection {
        Unknown,
        Meta(isize),
        Default,
        Develop,
    }
    let hunks = split_raw_hunks(hunk_lines)?;
    let parse_side = |side_char: char, out: &mut BTreeMap<Key, Package>| -> Option<()> {
        let mut entries: Vec<(Option<&'static str>, String)> = Vec::new();
        for hunk in &hunks {
            let side: Vec<(bool, &str)> = hunk
                .iter()
                .filter_map(|&(kind, rest)| {
                    (kind == ' ' || kind == side_char).then_some((kind == side_char, rest))
                })
                .collect();
            let mut pipfile_section = PipfileSection::Unknown;
            let mut in_meta_hash = false;
            let mut key: Option<String> = None;
            let mut key_section: Option<&'static str> = None;
            let mut buf = String::new();
            let mut depth = 0isize;
            let mut obj_changed = false;
            let finish_obj =
                |key: &mut Option<String>,
                 key_section: &mut Option<&'static str>,
                 buf: &mut String,
                 obj_changed: &mut bool,
                 entries: &mut Vec<(Option<&'static str>, String)>| {
                    if let Some(name) = key.take()
                        && *obj_changed
                    {
                        entries.push((
                            key_section.take(),
                            format!("\"{name}\":{}", buf.trim_end_matches(',')),
                        ));
                    } else {
                        *key_section = None;
                    }
                    buf.clear();
                    *obj_changed = false;
                };
            for (idx, &(changed, raw)) in side.iter().enumerate() {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if depth == 0 {
                    if format == LockFormat::Pipfile
                        && let PipfileSection::Meta(meta_depth) = pipfile_section
                    {
                        let delta = json_brace_delta(trimmed);
                        if meta_depth == 1 && !changed && trimmed == "\"hash\": {" {
                            in_meta_hash = true;
                        }
                        if in_meta_hash && meta_depth >= 2 && delta > 0 {
                            return None;
                        }
                        if changed {
                            if !in_meta_hash || meta_depth != 2 || delta != 0 {
                                return None;
                            }
                            let obj: serde_json::Map<String, serde_json::Value> =
                                serde_json::from_str(&format!(
                                    "{{{}}}",
                                    trimmed.strip_suffix(',').unwrap_or(trimmed)
                                ))
                                .ok()?;
                            if obj.len() != 1
                                || !obj.get("sha256").is_some_and(serde_json::Value::is_string)
                            {
                                return None;
                            }
                        }
                        let next_depth = meta_depth + delta;
                        if next_depth <= 0 {
                            pipfile_section = PipfileSection::Unknown;
                            in_meta_hash = false;
                        } else {
                            if next_depth <= 1 {
                                in_meta_hash = false;
                            }
                            pipfile_section = PipfileSection::Meta(next_depth);
                        }
                        continue;
                    }
                    if let Some((k, rest)) = trimmed.split_once(':') {
                        let rest_t = rest.trim();
                        if rest_t.starts_with('{') {
                            let name = unquote_lock_scalar(k);
                            if format == LockFormat::Pipfile {
                                match name {
                                    "_meta" | "default" | "develop" => {
                                        if pipfile_section != PipfileSection::Unknown
                                            || (name == "_meta" && changed)
                                        {
                                            return None;
                                        }
                                        if rest_t == "{" {
                                            pipfile_section = match name {
                                                "_meta" => {
                                                    in_meta_hash = false;
                                                    PipfileSection::Meta(1)
                                                }
                                                "default" => PipfileSection::Default,
                                                _ => PipfileSection::Develop,
                                            };
                                            continue;
                                        }
                                        if rest_t.strip_suffix(',').unwrap_or(rest_t) == "{}" {
                                            continue;
                                        }
                                        return None;
                                    }
                                    "hash" | "requires" | "" => return None,
                                    _ => {}
                                }
                            }
                            let pkg_section = match format {
                                LockFormat::NuGet => {
                                    let is_pkg_field = |s: &str| {
                                        s.starts_with("\"type\"")
                                            || s.starts_with("\"resolved\"")
                                            || s.starts_with("\"requested\"")
                                            || s.starts_with("\"contentHash\"")
                                    };
                                    let is_pkg = !name.is_empty()
                                        && name != "dependencies"
                                        && (rest_t.contains("\"type\"")
                                            || rest_t.contains("\"resolved\"")
                                            || side[idx + 1..]
                                                .iter()
                                                .find(|(_, l)| !l.trim().is_empty())
                                                .is_some_and(|(_, l)| is_pkg_field(l.trim())));
                                    is_pkg.then_some(None)
                                }
                                LockFormat::Pipfile => match pipfile_section {
                                    PipfileSection::Default => Some(Some("default")),
                                    PipfileSection::Develop => Some(Some("develop")),
                                    // Ambiguous Pipfile.lock section context: fail closed.
                                    PipfileSection::Unknown | PipfileSection::Meta(_) => {
                                        return None;
                                    }
                                },
                                _ => None,
                            };
                            if let Some(sec) = pkg_section {
                                key = Some(name.to_owned());
                                key_section = sec;
                                buf.clear();
                                buf.push_str(rest_t);
                                obj_changed = changed;
                                depth = json_brace_delta(rest_t);
                                if depth <= 0 {
                                    depth = 0;
                                    finish_obj(
                                        &mut key,
                                        &mut key_section,
                                        &mut buf,
                                        &mut obj_changed,
                                        &mut entries,
                                    );
                                }
                                continue;
                            }
                        }
                    }
                    if format == LockFormat::Pipfile
                        && matches!(
                            pipfile_section,
                            PipfileSection::Default | PipfileSection::Develop
                        )
                        && matches!(trimmed, "}" | "},")
                    {
                        pipfile_section = PipfileSection::Unknown;
                    }
                    if changed && !matches!(trimmed, "{" | "}" | "}," | "]" | "]," | ",") {
                        return None;
                    }
                } else {
                    buf.push('\n');
                    buf.push_str(trimmed);
                    let delta = json_brace_delta(trimmed);
                    let closing_brace_only = matches!(trimmed, "}" | "},") && depth + delta <= 0;
                    if !closing_brace_only {
                        obj_changed |= changed;
                    }
                    depth += delta;
                    if depth <= 0 {
                        depth = 0;
                        finish_obj(
                            &mut key,
                            &mut key_section,
                            &mut buf,
                            &mut obj_changed,
                            &mut entries,
                        );
                    }
                }
            }
            if depth > 0 && obj_changed {
                return None;
            }
        }
        for (sec, entry) in &entries {
            let wrapped = match format {
                LockFormat::NuGet => {
                    format!("{{\"version\":1,\"dependencies\":{{\"hunk\":{{{entry}}}}}}}")
                }
                LockFormat::Pipfile => match *sec {
                    Some("default") => {
                        format!("{{\"_meta\":{{\"pipfile-spec\":6}},\"default\":{{{entry}}}}}")
                    }
                    Some("develop") => format!(
                        "{{\"_meta\":{{\"pipfile-spec\":6}},\"default\":{{}},\"develop\":{{{entry}}}}}"
                    ),
                    _ => return None,
                },
                _ => unreachable!(),
            };
            merge_parsed(parse_format(format, &wrapped)?, out)?;
        }
        Some(())
    };
    parse_side('-', old_pkgs)?;
    parse_side('+', new_pkgs)?;
    Some(())
}

fn compare_deno_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DenoSec {
        Unknown,
        Npm,
        Jsr,
        Remote,
    }
    let parse_side = |side: &[(bool, &str)],
                      out: &mut BTreeMap<Key, Package>,
                      touched: &mut BTreeSet<Key>,
                      unmodeled_entries: &mut BTreeMap<String, serde_json::Value>|
     -> Option<()> {
        let mut sec = DenoSec::Unknown;
        let mut key: Option<String> = None;
        let mut buf = String::new();
        let mut depth = 0isize;
        let mut obj_changed = false;
        let finish_pkg = |sec: DenoSec,
                          key: Option<String>,
                          buf: &str,
                          obj_changed: bool,
                          out: &mut BTreeMap<Key, Package>,
                          touched: &mut BTreeSet<Key>,
                          unmodeled_entries: &mut BTreeMap<String, serde_json::Value>|
         -> Option<()> {
            let reg = match sec {
                DenoSec::Npm => "npm",
                DenoSec::Jsr => "jsr",
                _ => return None,
            };
            let obj_str = buf.trim_end_matches(',');
            if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(obj_str).is_err()
            {
                return (!obj_changed).then_some(());
            }
            let k = serde_json::to_string(&key?).ok()?;
            let wrapped = format!("{{\"version\":\"5\",\"{reg}\":{{{k}:{obj_str}}}}}");
            if let Some(unmod) = deno_unmodeled(&wrapped) {
                for (ek, ev) in unmod.entries {
                    if !ek.starts_with("spec:") {
                        unmodeled_entries.insert(ek, ev);
                    }
                }
            }
            commit_parsed_block(deno_packages(&wrapped), obj_changed, out, touched)
        };
        for &(changed, raw) in side {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if depth == 0 {
                if let Some((k, rest)) = trimmed.split_once(':') {
                    let name = unquote_lock_scalar(k);
                    let rest_t = rest.trim();
                    if sec == DenoSec::Unknown {
                        match (name, rest_t) {
                            ("npm", "{") => {
                                if changed {
                                    return None;
                                }
                                sec = DenoSec::Npm;
                                continue;
                            }
                            ("jsr", "{") => {
                                if changed {
                                    return None;
                                }
                                sec = DenoSec::Jsr;
                                continue;
                            }
                            ("remote", "{") => {
                                if changed {
                                    return None;
                                }
                                sec = DenoSec::Remote;
                                continue;
                            }
                            ("packages", "{") if !changed => continue,
                            _ => {}
                        }
                    } else if sec == DenoSec::Remote {
                        let entry = trimmed.trim_end_matches(',');
                        let wrapped = format!("{{\"version\":\"5\",\"remote\":{{{entry}}}}}");
                        commit_parsed_block(deno_packages(&wrapped), changed, out, touched)?;
                        continue;
                    } else if matches!(sec, DenoSec::Npm | DenoSec::Jsr)
                        && rest_t.starts_with('{')
                        && parse_deno_pkg_key(name).is_some()
                    {
                        key = Some(name.to_owned());
                        buf.clear();
                        buf.push_str(rest_t);
                        obj_changed = changed;
                        depth = json_brace_delta(rest_t);
                        if depth < 0 {
                            return None;
                        }
                        if depth == 0 {
                            finish_pkg(
                                sec,
                                key.take(),
                                &buf,
                                obj_changed,
                                out,
                                touched,
                                unmodeled_entries,
                            )?;
                            buf.clear();
                            obj_changed = false;
                        }
                        continue;
                    }
                }
                if matches!(trimmed, "}" | "},") {
                    sec = DenoSec::Unknown;
                    continue;
                }
                if changed && !matches!(trimmed, "{" | "]" | "]," | ",") {
                    return None;
                }
            } else {
                buf.push('\n');
                buf.push_str(trimmed);
                let delta = json_brace_delta(trimmed);
                let closing_only = matches!(trimmed, "}" | "},") && depth + delta <= 0;
                if !closing_only {
                    obj_changed |= changed;
                }
                depth += delta;
                if depth < 0 {
                    return None;
                }
                if depth == 0 {
                    finish_pkg(
                        sec,
                        key.take(),
                        &buf,
                        obj_changed,
                        out,
                        touched,
                        unmodeled_entries,
                    )?;
                    buf.clear();
                    obj_changed = false;
                }
            }
        }
        if depth > 0 && obj_changed {
            return None;
        }
        Some(())
    };
    for hunk in hunks {
        let hunk_changed = hunk.iter().any(|&(k, r)| k != ' ' && !r.trim().is_empty());
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        let mut old_unmod = BTreeMap::new();
        let mut new_unmod = BTreeMap::new();
        parse_side(&old_side, &mut hunk_old, &mut touched, &mut old_unmod)?;
        parse_side(&new_side, &mut hunk_new, &mut touched, &mut new_unmod)?;
        for (ek, ov) in &old_unmod {
            if new_unmod.get(ek).is_some_and(|nv| nv != ov) {
                return None;
            }
        }
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

fn compare_pixi_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PixiSec {
        Unknown,
        Packages,
        FailClosed,
    }
    let parse_side = |side: &[(bool, &str)],
                      out: &mut BTreeMap<Key, Package>,
                      touched: &mut BTreeSet<Key>,
                      extras: &mut BTreeMap<Key, BTreeSet<String>>|
     -> Option<()> {
        let mut sec = PixiSec::Unknown;
        let mut item_indent: Option<usize> = None;
        let mut blk: Vec<&str> = Vec::new();
        let mut blk_changed = false;
        let flush = |blk: &mut Vec<&str>,
                     blk_changed: &mut bool,
                     out: &mut BTreeMap<Key, Package>,
                     touched: &mut BTreeSet<Key>,
                     extras: &mut BTreeMap<Key, BTreeSet<String>>|
         -> Option<()> {
            if blk.is_empty() {
                return Some(());
            }
            let was_changed = std::mem::take(blk_changed);
            let snippet = format!("version: 6\npackages:\n{}\n", blk.join("\n"));
            blk.clear();
            let parsed = if let Some(doc) = parse_pixi_doc(&snippet) {
                for p in &doc.packages {
                    if let Some((key, _, _)) = pixi_package_identity(p) {
                        extras
                            .entry(key)
                            .or_default()
                            .extend(p.extra_lines.iter().cloned());
                    }
                }
                pixi_doc_to_packages(&doc)
            } else {
                None
            };
            commit_parsed_block(parsed, was_changed, out, touched)
        };
        for &(changed, raw) in side {
            let Some((indent, line, trimmed)) = indent_line(raw, true) else {
                continue;
            };
            if indent == 0 && !trimmed.starts_with("- ") {
                flush(&mut blk, &mut blk_changed, out, touched, extras)?;
                item_indent = None;
                if changed {
                    return None;
                }
                sec = match trimmed {
                    "packages:" | "packages: []" => PixiSec::Packages,
                    _ => PixiSec::FailClosed,
                };
                continue;
            }
            if sec == PixiSec::FailClosed {
                if changed {
                    return None;
                }
                continue;
            }
            let is_pkg_start = indent <= 2
                && trimmed
                    .strip_prefix("- ")
                    .and_then(|r| r.split_once(':'))
                    .is_some_and(|(k, _)| matches!(unquote_lock_scalar(k), "conda" | "pypi"));
            if is_pkg_start && (item_indent.is_none() || item_indent == Some(indent)) {
                flush(&mut blk, &mut blk_changed, out, touched, extras)?;
                item_indent = Some(indent);
                blk.push(line);
                blk_changed = changed;
            } else if !blk.is_empty() && item_indent.is_some_and(|i| indent >= i + 2) {
                blk.push(line);
                blk_changed |= changed;
            } else if changed {
                return None;
            }
        }
        flush(&mut blk, &mut blk_changed, out, touched, extras)
    };
    for hunk in hunks {
        let hunk_changed = hunk
            .iter()
            .any(|&(k, r)| k != ' ' && indent_line(r, true).is_some());
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        let mut old_extras = BTreeMap::new();
        let mut new_extras = BTreeMap::new();
        parse_side(&old_side, &mut hunk_old, &mut touched, &mut old_extras)?;
        parse_side(&new_side, &mut hunk_new, &mut touched, &mut new_extras)?;
        for (k, oe) in &old_extras {
            if new_extras.get(k).is_some_and(|ne| ne != oe) {
                return None;
            }
        }
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

fn hcl_brace_delta(line: &str) -> isize {
    let mut delta = 0isize;
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'#' || (b == b'/' && bytes.get(i + 1) == Some(&b'/')) {
            break;
        }
        match b {
            b'"' => in_string = true,
            b'{' => delta += 1,
            b'}' => delta -= 1,
            _ => {}
        }
        i += 1;
    }
    delta
}

fn compare_terraform_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    let parse_side = |side: &[(bool, &str)],
                      out: &mut BTreeMap<Key, Package>,
                      touched: &mut BTreeSet<Key>,
                      constraints: &mut BTreeMap<(String, String), Option<String>>|
     -> Option<()> {
        let mut buf = String::new();
        let mut depth = 0isize;
        let mut blk_changed = false;
        let finish = |buf: &mut String,
                      blk_changed: &mut bool,
                      out: &mut BTreeMap<Key, Package>,
                      touched: &mut BTreeSet<Key>,
                      constraints: &mut BTreeMap<(String, String), Option<String>>|
         -> Option<()> {
            let was_changed = std::mem::take(blk_changed);
            let snippet = std::mem::take(buf);
            match parse_terraform_lock(&snippet) {
                Some(provs) => {
                    let mut parsed = BTreeMap::new();
                    for p in provs {
                        constraints.insert((p.address.clone(), p.version.clone()), p.constraints);
                        insert_merged(
                            &mut parsed,
                            p.address,
                            p.version,
                            None,
                            join_nonempty(p.hashes, ", "),
                            BTreeSet::new(),
                        )?;
                    }
                    commit_parsed_block(Some(parsed), was_changed, out, touched)
                }
                None => (!was_changed).then_some(()),
            }
        };
        for &(changed, raw) in side {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            if depth == 0 {
                if trimmed.starts_with("provider ") && trimmed.contains('{') {
                    buf.clear();
                    buf.push_str(raw);
                    buf.push('\n');
                    blk_changed = changed;
                    depth = hcl_brace_delta(raw);
                    if depth < 0 {
                        return None;
                    }
                    if depth == 0 {
                        finish(&mut buf, &mut blk_changed, out, touched, constraints)?;
                    }
                } else if changed {
                    return None;
                }
            } else {
                buf.push_str(raw);
                buf.push('\n');
                let delta = hcl_brace_delta(raw);
                let closing_only = trimmed == "}" && depth + delta <= 0;
                if !closing_only {
                    blk_changed |= changed;
                }
                depth += delta;
                if depth < 0 {
                    return None;
                }
                if depth == 0 {
                    finish(&mut buf, &mut blk_changed, out, touched, constraints)?;
                }
            }
        }
        if depth > 0 && blk_changed {
            return None;
        }
        Some(())
    };

    for hunk in hunks {
        let hunk_changed = hunk.iter().any(|&(k, r)| {
            let t = r.trim();
            k != ' ' && !t.is_empty() && !t.starts_with('#') && !t.starts_with("//")
        });
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        let mut old_constraints = BTreeMap::new();
        let mut new_constraints = BTreeMap::new();
        parse_side(&old_side, &mut hunk_old, &mut touched, &mut old_constraints)?;
        parse_side(&new_side, &mut hunk_new, &mut touched, &mut new_constraints)?;
        for (nv, old_c) in &old_constraints {
            if new_constraints.get(nv).is_some_and(|new_c| new_c != old_c) {
                return None;
            }
        }
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

fn compare_conan_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConanSec {
        Unknown,
        Req(&'static str),
        FailClosed,
    }
    compare_hunks_with_side(
        hunks,
        |r| !r.trim().is_empty(),
        |side, out, touched| {
            let mut sec = ConanSec::Unknown;
            for &(changed, raw) in side {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some((k, rest)) = trimmed.split_once(':') {
                    let key = unquote_lock_scalar(k);
                    let rest_t = rest.trim();
                    if let Some(&scope) = CONAN_REQ_SECTIONS.iter().find(|&&s| s == key) {
                        if rest_t == "[" {
                            sec = ConanSec::Req(scope);
                            continue;
                        }
                        if rest_t.strip_suffix(',').unwrap_or(rest_t) == "[]" {
                            sec = ConanSec::Unknown;
                            continue;
                        }
                    }
                    if changed {
                        return None;
                    }
                    if rest_t.ends_with('[') || rest_t.ends_with('{') {
                        sec = ConanSec::FailClosed;
                    }
                    continue;
                }
                if matches!(trimmed, "]" | "]," | "{" | "}" | "},") {
                    if trimmed.starts_with(']') {
                        sec = ConanSec::Unknown;
                    }
                    continue;
                }
                if sec == ConanSec::FailClosed {
                    if changed {
                        return None;
                    }
                    continue;
                }
                let item = trimmed.strip_suffix(',').unwrap_or(trimmed).trim();
                if item.len() >= 2 && item.starts_with('"') && item.ends_with('"') {
                    let scope = match sec {
                        ConanSec::Req(s) => Some(s),
                        // Mid-array hunk without header: only accept standard top-level array
                        // indentation (<=4 spaces) so deeper `"overrides"` entries fail closed.
                        ConanSec::Unknown
                            if raw.bytes().take_while(|&b| b == b' ').count() <= 4 =>
                        {
                            Some("requires")
                        }
                        _ => None,
                    };
                    if let (Some(scope), Ok(ref_str)) =
                        (scope, serde_json::from_str::<String>(item))
                        && let Some(parsed) = parse_conan_ref(&ref_str)
                    {
                        let source = conan_source(scope, parsed.user_channel);
                        let key = (
                            parsed.name.to_owned(),
                            parsed.version.to_owned(),
                            source.clone(),
                        );
                        if changed {
                            touched.insert(key);
                        }
                        insert_merged(
                            out,
                            parsed.name.to_owned(),
                            parsed.version.to_owned(),
                            source,
                            parsed.rrev.map(str::to_owned),
                            BTreeSet::new(),
                        )?;
                        continue;
                    }
                }
                if changed {
                    return None;
                }
            }
            Some(())
        },
        old_pkgs,
        new_pkgs,
    )
}

fn compare_renv_hunks(
    hunks: &[Vec<(char, &str)>],
    old_pkgs: &mut BTreeMap<Key, Package>,
    new_pkgs: &mut BTreeMap<Key, Package>,
) -> Option<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RenvSec {
        Unknown,
        Packages,
        FailClosed(isize),
    }
    let parse_side = |side: &[(bool, &str)],
                      out: &mut BTreeMap<Key, Package>,
                      touched: &mut BTreeSet<Key>,
                      unmodeled_entries: &mut BTreeMap<String, serde_json::Value>|
     -> Option<()> {
        let mut sec = RenvSec::Unknown;
        let mut key: Option<String> = None;
        let mut buf = String::new();
        let mut depth = 0isize;
        let mut obj_changed = false;
        let finish_pkg = |key: Option<String>,
                          buf: &str,
                          obj_changed: bool,
                          out: &mut BTreeMap<Key, Package>,
                          touched: &mut BTreeSet<Key>,
                          unmodeled_entries: &mut BTreeMap<String, serde_json::Value>|
         -> Option<()> {
            let obj_str = buf.trim_end_matches(',');
            if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(obj_str).is_err()
            {
                return (!obj_changed).then_some(());
            }
            let k = serde_json::to_string(&key?).ok()?;
            let wrapped = format!("{{\"R\":{{\"Version\":\"0\"}},\"Packages\":{{{k}:{obj_str}}}}}");
            if let Some(unmod) = renv_unmodeled(&wrapped) {
                unmodeled_entries.extend(unmod.entries);
            }
            commit_parsed_block(renv_packages(&wrapped), obj_changed, out, touched)
        };
        for &(changed, raw) in side {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let RenvSec::FailClosed(fc_depth) = sec {
                if changed {
                    return None;
                }
                let next = fc_depth + json_brace_delta(trimmed);
                sec = if next <= 0 {
                    RenvSec::Unknown
                } else {
                    RenvSec::FailClosed(next)
                };
                continue;
            }
            if depth == 0 {
                if let Some((k, rest)) = trimmed.split_once(':') {
                    let name = unquote_lock_scalar(k);
                    let rest_t = rest.trim();
                    if name == "Packages" && rest_t == "{" {
                        if changed {
                            return None;
                        }
                        sec = RenvSec::Packages;
                        continue;
                    }
                    if matches!(name, "R" | "Bioconductor" | "Python" | "Repositories") {
                        if changed {
                            return None;
                        }
                        let delta = json_brace_delta(rest_t);
                        if delta > 0 {
                            sec = RenvSec::FailClosed(delta);
                        }
                        continue;
                    }
                    if rest_t.starts_with('{') && !name.is_empty() {
                        key = Some(name.to_owned());
                        buf.clear();
                        buf.push_str(rest_t);
                        obj_changed = changed;
                        depth = json_brace_delta(rest_t);
                        if depth < 0 {
                            return None;
                        }
                        if depth == 0 {
                            finish_pkg(
                                key.take(),
                                &buf,
                                obj_changed,
                                out,
                                touched,
                                unmodeled_entries,
                            )?;
                            buf.clear();
                            obj_changed = false;
                        }
                        continue;
                    }
                }
                if matches!(trimmed, "}" | "},") {
                    sec = RenvSec::Unknown;
                    continue;
                }
                if changed && !matches!(trimmed, "{" | "]" | "]," | ",") {
                    return None;
                }
            } else {
                buf.push('\n');
                buf.push_str(trimmed);
                let delta = json_brace_delta(trimmed);
                let closing_only = matches!(trimmed, "}" | "},") && depth + delta <= 0;
                if !closing_only {
                    obj_changed |= changed;
                }
                depth += delta;
                if depth < 0 {
                    return None;
                }
                if depth == 0 {
                    finish_pkg(
                        key.take(),
                        &buf,
                        obj_changed,
                        out,
                        touched,
                        unmodeled_entries,
                    )?;
                    buf.clear();
                    obj_changed = false;
                }
            }
        }
        if depth > 0 && obj_changed {
            return None;
        }
        Some(())
    };
    for hunk in hunks {
        let hunk_changed = hunk.iter().any(|&(k, r)| k != ' ' && !r.trim().is_empty());
        let old_side = hunk_side(hunk, '-');
        let new_side = hunk_side(hunk, '+');
        let mut hunk_old = BTreeMap::new();
        let mut hunk_new = BTreeMap::new();
        let mut touched = BTreeSet::new();
        let mut old_unmod = BTreeMap::new();
        let mut new_unmod = BTreeMap::new();
        parse_side(&old_side, &mut hunk_old, &mut touched, &mut old_unmod)?;
        parse_side(&new_side, &mut hunk_new, &mut touched, &mut new_unmod)?;
        for (ek, ov) in &old_unmod {
            if new_unmod.get(ek).is_some_and(|nv| nv != ov) {
                return None;
            }
        }
        merge_hunk_diff(
            hunk_old,
            hunk_new,
            &touched,
            hunk_changed,
            old_pkgs,
            new_pkgs,
        )?;
    }
    Some(())
}

/// Fallback hunk-based dependency diff when git blobs are absent locally (such as
/// remote `gh pr diff` / `glab mr diff` patches). Conservative: returns `None` if
/// changed lines cannot be confidently attributed to parsed packages.
fn compare_hunks(format: LockFormat, hunk_lines: &[&str]) -> Option<Changes> {
    let raw_hunks = split_raw_hunks(hunk_lines)?;
    let mut old_pkgs: BTreeMap<Key, Package> = BTreeMap::new();
    let mut new_pkgs: BTreeMap<Key, Package> = BTreeMap::new();
    match format {
        LockFormat::GoSum | LockFormat::Gradle => {
            let skip_comment = format == LockFormat::Gradle;
            let collect = |side_char: char| {
                let mut text = String::new();
                for hunk in &raw_hunks {
                    for &(_, line) in &hunk_side(hunk, side_char) {
                        let trimmed = line.trim();
                        if skip_comment && (trimmed.is_empty() || trimmed.starts_with('#')) {
                            continue;
                        }
                        text.push_str(line);
                        text.push('\n');
                    }
                }
                parse_format(format, &text)
            };
            old_pkgs = collect('-')?;
            new_pkgs = collect('+')?;
        }
        LockFormat::Mix => {
            let accept = |t: &str| t.starts_with('"') && (t.ends_with("},") || t.ends_with('}'));
            for &line in hunk_lines {
                if let Some(rest) = line.strip_prefix('+').or_else(|| line.strip_prefix('-')) {
                    let trimmed = rest.trim();
                    if trimmed.is_empty()
                        || trimmed.starts_with('#')
                        || matches!(trimmed, "%{" | "}")
                    {
                        continue;
                    }
                    if !accept(trimmed) {
                        return None;
                    }
                }
            }
            let build = |side_char: char| {
                let mut entries = String::from("%{\n");
                for hunk in &raw_hunks {
                    for &(_, line) in &hunk_side(hunk, side_char) {
                        let trimmed = line.trim();
                        if accept(trimmed) {
                            entries.push_str(trimmed);
                            if !trimmed.ends_with(',') {
                                entries.push(',');
                            }
                            entries.push('\n');
                        }
                    }
                }
                entries.push_str("}\n");
                mix_packages(&entries)
            };
            old_pkgs = build('-')?;
            new_pkgs = build('+')?;
        }
        LockFormat::Pubspec => compare_pubspec_hunks(hunk_lines, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Podfile => compare_podfile_hunks(hunk_lines, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::NuGet | LockFormat::Pipfile => {
            compare_json_map_hunks(format, hunk_lines, &mut old_pkgs, &mut new_pkgs)?;
        }
        LockFormat::Bun => compare_bun_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Cargo | LockFormat::Uv | LockFormat::Poetry | LockFormat::Pdm => {
            compare_toml_hunks(format, &raw_hunks, &mut old_pkgs, &mut new_pkgs)?;
        }
        LockFormat::Gemfile => compare_gemfile_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Yarn => compare_yarn_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Pnpm => compare_pnpm_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Npm | LockFormat::Composer | LockFormat::Flake | LockFormat::SwiftResolved => {
            compare_json_object_hunks(format, &raw_hunks, &mut old_pkgs, &mut new_pkgs)?;
        }
        LockFormat::Deno => compare_deno_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Pixi => compare_pixi_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Terraform => {
            compare_terraform_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?;
        }
        LockFormat::Conan => compare_conan_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
        LockFormat::Renv => compare_renv_hunks(&raw_hunks, &mut old_pkgs, &mut new_pkgs)?,
    }
    if old_pkgs.is_empty() && new_pkgs.is_empty() {
        return None;
    }
    let changes = compare_packages(&old_pkgs, &new_pkgs)?;
    let has_any = !changes.added.is_empty()
        || !changes.removed.is_empty()
        || !changes.updated.is_empty()
        || !changes.links.is_empty()
        || !changes.flags.is_empty();
    has_any.then_some(changes)
}

#[cfg(test)]
fn compare(old: &str, new: &str) -> Option<Changes> {
    compare_format(LockFormat::Cargo, old, new)
}

fn compare_format(format: LockFormat, old: &str, new: &str) -> Option<Changes> {
    let old = parse_format(format, old)?;
    let new = parse_format(format, new)?;
    compare_packages(&old, &new)
}

/// How many sources each name and version is locked from.
fn versions(packages: &BTreeMap<Key, Package>) -> BTreeMap<(&str, &str), usize> {
    let mut versions = BTreeMap::new();
    for (name, version, _) in packages.keys() {
        *versions
            .entry((name.as_str(), version.as_str()))
            .or_default() += 1;
    }
    versions
}

/// The names a package depends on. An entry such as `foo 1.0.0 (registry+…)`
/// carries a version only when several versions of `foo` are locked.
fn links(package: &Package) -> BTreeSet<&str> {
    package
        .dependencies
        .iter()
        .map(|entry| entry.split(' ').next().unwrap_or(entry))
        .collect()
}

fn compare_packages(old: &BTreeMap<Key, Package>, new: &BTreeMap<Key, Package>) -> Option<Changes> {
    let (before, after) = (versions(old), versions(new));
    let mut changes = Changes::default();
    // Packages whose name, version and source the other revision does not lock, by
    // name and version.
    let mut left: BTreeMap<(&str, &str), Vec<&Package>> = BTreeMap::new();
    let mut right: BTreeMap<(&str, &str), Vec<&Package>> = BTreeMap::new();
    for (key, package) in old {
        match new.get(key) {
            Some(now) => changes.kept(package, now),
            None => left
                .entry((&package.name, &package.version))
                .or_default()
                .push(package),
        }
    }
    for (key, package) in new {
        if !old.contains_key(key) {
            right
                .entry((&package.name, &package.version))
                .or_default()
                .push(package);
        }
    }
    let mut gone: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
    let mut came: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
    for (version, was) in left {
        let now = right.remove(&version).unwrap_or_default();
        match (was.as_slice(), now.as_slice()) {
            // A version locked from one source in each revision, and they differ.
            ([was], [now]) => changes.kept(was, now),
            // A version still locked, from other sources than before.
            _ if after.contains_key(&version) => {
                changes.sources("removed from", &was);
                changes.sources("added to", &now);
            }
            _ => gone.entry(version.0).or_default().extend(was),
        }
    }
    for (version, now) in right {
        if before.contains_key(&version) {
            changes.sources("added to", &now);
        } else {
            came.entry(version.0).or_default().extend(now);
        }
    }
    for (name, was) in &gone {
        match (was.as_slice(), came.get(name).map(Vec::as_slice)) {
            ([was], Some([now])) => {
                changes
                    .updated
                    .push(format!("{name} {} -> {}", was.version, now.version));
                changes.check_source_swap(was, now);
                changes.link(was, now, name);
                came.remove(name);
            }
            _ => changes
                .removed
                .extend(was.iter().map(|p| entry(&before, p))),
        }
    }
    changes.added = came.values().flatten().map(|p| entry(&after, p)).collect();
    Some(changes)
}

const MAX_LISTED_ITEMS: usize = 20;
const MAX_LIST_BYTES: usize = 800;

fn is_url_or_vcs_spec(s: &str) -> bool {
    s.contains("://")
        || s.starts_with("git+")
        || s.starts_with("github:")
        || s.starts_with("git:")
        || s.starts_with("file:")
        || s.starts_with("tarball:")
}

fn normalize_url_or_locator(raw: &str) -> String {
    let s = strip_url_query(raw.trim());
    // Strip trailing `@commit` suffix after a host/path (e.g. `https://github.com/org/repo.git@abc`).
    let stripped = if let Some(scheme_end) = s.find("://") {
        let after = &s[scheme_end + 3..];
        if let Some(slash) = after.find('/') {
            let path = &after[slash..];
            if let Some(at) = path.rfind('@') {
                &s[..scheme_end + 3 + slash + at]
            } else {
                s
            }
        } else {
            s
        }
    } else if let Some(at) = s.rfind('@')
        && (s.starts_with("git:") || s.starts_with("github:"))
    {
        &s[..at]
    } else {
        s
    };
    if stripped.starts_with("registry+") {
        return stripped.trim_end_matches('/').to_owned();
    }
    if stripped.starts_with("git+")
        || stripped.starts_with("ssh://")
        || stripped.starts_with("git://")
        || stripped.starts_with("git:")
        || stripped.starts_with("github:")
        || stripped.ends_with(".git")
    {
        return stripped.trim_end_matches('/').to_owned();
    }
    if stripped.contains("://") {
        let origin = url_origin(stripped).to_ascii_lowercase();
        if origin == "https://api.github.com" {
            let rest = &stripped[url_origin(stripped).len()..];
            let mut segs = rest.trim_start_matches('/').split('/');
            if let (Some("repos"), Some(owner), Some(repo)) =
                (segs.next(), segs.next(), segs.next())
            {
                return format!(
                    "https://api.github.com/repos/{}/{}",
                    owner.to_ascii_lowercase(),
                    repo.to_ascii_lowercase()
                );
            }
        }
        return origin;
    }
    stripped.trim_end_matches('/').to_owned()
}

fn normalize_source_piece(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return "default".to_owned();
    }
    // Inline TOML table `{ registry = "..." }` (from uv.lock hunk fallback).
    if let Some(inner) = s.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let mut pairs = BTreeMap::new();
        for part in inner.split(',') {
            if let Some((k, v)) = part.split_once('=') {
                let key = k.trim();
                let val = unquote_lock_scalar(v);
                if !matches!(key, "resolved_reference" | "rev" | "commit" | "reference")
                    && !key.is_empty()
                {
                    pairs.insert(key.to_owned(), normalize_url_or_locator(val));
                }
            }
        }
        if !pairs.is_empty() {
            return pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
        }
    }
    // Comma-separated `key=value` pairs (uv.lock, poetry.lock, pdm.lock, renv.lock, Pipfile.lock).
    let looks_kv = s.contains('=')
        && s.find("://")
            .is_none_or(|pos| s.find('=').is_none_or(|eq| pos >= eq))
        && s.split(", ").all(|part| {
            part.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
        });
    if looks_kv {
        let mut pairs = BTreeMap::new();
        for part in s.split(", ") {
            if let Some((k, v)) = part.split_once('=')
                && !matches!(k, "resolved_reference" | "rev" | "commit" | "reference")
            {
                pairs.insert(k.to_owned(), normalize_url_or_locator(v));
            }
        }
        if !pairs.is_empty() {
            return pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
        }
    }
    // Prefixed format sources (`registry:URL`, `npm:URL`, `jsr:URL`, `hosted:URL`, `http:URL`, `git:URL`).
    for prefix in ["registry:", "npm:", "jsr:", "hosted:", "http:", "git:"] {
        if let Some(rest) = s.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return format!("{prefix}{}", normalize_url_or_locator(rest));
        }
    }
    // Yarn Berry locator (`name@npm:1.0.0`, `name@https://evil.example/pkg.tgz`, `name@git+https://...`).
    if !s.contains(' ')
        && !s.starts_with(['/', '.'])
        && s.find("://").is_none_or(|scheme| {
            !s[..scheme]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-')
        })
        && let Some((_, rest)) = split_npm_descriptor(s)
    {
        if rest.contains("://") || rest.starts_with("git+") {
            return normalize_url_or_locator(rest);
        }
        if let Some((proto, _)) = rest.split_once(':') {
            return proto.to_owned();
        }
    }
    normalize_url_or_locator(s)
}

fn source_origin(source: Option<&str>) -> String {
    let Some(s) = source.map(str::trim).filter(|s| !s.is_empty()) else {
        return "default".to_owned();
    };
    if s.contains(" | ") {
        s.split(" | ")
            .map(normalize_source_piece)
            .collect::<Vec<_>>()
            .join(" | ")
    } else {
        normalize_source_piece(s)
    }
}

fn format_bounded_list(items: &[String], separator: &str) -> String {
    let mut out = String::new();
    let mut shown = 0usize;
    for item in items {
        let extra = if shown == 0 {
            item.len()
        } else {
            separator.len() + item.len()
        };
        if shown > 0 && (shown >= MAX_LISTED_ITEMS || out.len() + extra > MAX_LIST_BYTES) {
            break;
        }
        if shown > 0 {
            out.push_str(separator);
        }
        out.push_str(item);
        shown += 1;
    }
    if shown < items.len() {
        out.push_str(&format!(" +{} more", items.len() - shown));
    }
    out
}

/// A package as the lists name it, with its source when its version is locked
/// from several.
fn entry(versions: &BTreeMap<(&str, &str), usize>, package: &Package) -> String {
    let several = versions
        .get(&(package.name.as_str(), package.version.as_str()))
        .is_some_and(|&count| count > 1);
    match &package.source {
        Some(source) if several => format!("{} {} ({source})", package.name, package.version),
        _ => format!("{} {}", package.name, package.version),
    }
}

impl Changes {
    /// Whether no package, link, source or checksum changed.
    fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.updated.is_empty()
            && self.links.is_empty()
            && self.flags.is_empty()
    }

    /// A version present in both revisions: flag a source or checksum that changed,
    /// and note its dependency changes.
    fn kept(&mut self, was: &Package, now: &Package) {
        for (what, before, after) in [
            ("source", &was.source, &now.source),
            ("checksum", &was.checksum, &now.checksum),
        ] {
            if before != after {
                self.flags.push(format!(
                    "{what} changed on existing version {} {}: {} -> {}",
                    was.name,
                    was.version,
                    before.as_deref().unwrap_or("none"),
                    after.as_deref().unwrap_or("none")
                ));
            }
        }
        self.link(was, now, &was.name);
    }

    /// An updated package whose registry host or source transport swapped
    /// (e.g. `registry.npmjs.org` -> `evil.example` or `crates.io-index` -> `git+...`).
    fn check_source_swap(&mut self, was: &Package, now: &Package) {
        if source_origin(was.source.as_deref()) != source_origin(now.source.as_deref()) {
            self.flags.push(format!(
                "registry/source changed on updated package {} {} -> {}: {} -> {}",
                was.name,
                was.version,
                now.version,
                was.source.as_deref().unwrap_or("none"),
                now.source.as_deref().unwrap_or("none")
            ));
        }
    }

    /// Flag each source `how` (`added to` or `removed from`) a version that both
    /// revisions lock.
    fn sources(&mut self, how: &str, packages: &[&Package]) {
        for package in packages {
            self.flags.push(format!(
                "source {how} existing version {} {}: {}",
                package.name,
                package.version,
                package.source.as_deref().unwrap_or("none")
            ));
        }
    }

    fn link(&mut self, before: &Package, after: &Package, name: &str) {
        let (before, after) = (links(before), links(after));
        let mut change: Vec<String> = after
            .difference(&before)
            .map(|dep| format!("+{dep}"))
            .collect();
        change.extend(before.difference(&after).map(|dep| format!("-{dep}")));
        if !change.is_empty() {
            self.links.push(format!("{name} {}", change.join(" ")));
        }
    }

    /// The heading line and the lists that follow the flags.
    fn render(&self, path: &str, first: usize, last: usize) -> (String, String) {
        let mut counts = Vec::new();
        for (count, what) in [
            (self.added.len(), "added"),
            (self.removed.len(), "removed"),
            (self.updated.len(), "updated"),
            (self.links.len(), "with changed dependencies"),
        ] {
            if count > 0 {
                counts.push(format!("{count} {what}"));
            }
        }
        if !self.flags.is_empty() {
            counts.push(format!("{} source or checksum change(s)", self.flags.len()));
        }
        let summary = if counts.is_empty() {
            "no package changes".to_owned()
        } else {
            counts.join(", ")
        };
        let head = format!("{path} dependencies: {summary} [stdout:{first}-{last}]\n");
        let mut body = String::new();
        for (label, list, separator) in [
            ("added", &self.added, ", "),
            ("removed", &self.removed, ", "),
            ("updated", &self.updated, ", "),
            ("dependencies", &self.links, "; "),
        ] {
            if !list.is_empty() {
                body.push_str(&format!(
                    "  {label}: {}\n",
                    format_bounded_list(list, separator)
                ));
            }
        }
        (head, body)
    }
}

/// `patch` with each lockfile section replaced by its description (keeping its
/// `diff --git` line) and each large generated/snapshot section folded to one line.
pub fn view(patch: &str, sections: &[Section]) -> String {
    let mut out = String::with_capacity(patch.len());
    let mut lines = patch.split_inclusive('\n').enumerate().peekable();
    while let Some((index, line)) = lines.next() {
        let number = index + 1;
        if let Some(section) = sections.iter().find(|s| s.first == number) {
            if !section.generated {
                out.push_str(line);
            }
            out.push_str(&section.text());
            while lines.peek().is_some_and(|(i, _)| *i < section.last) {
                lines.next();
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// The flags of `sections` as lines that name the file, within about `budget` bytes:
/// at least the first, then a count of the rest.
pub fn flag_lines(sections: &[Section], budget: usize) -> String {
    let lines: Vec<String> = sections
        .iter()
        .flat_map(|s| s.flags.iter().map(|flag| format!("! {}: {flag}\n", s.path)))
        .collect();
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 && out.len() + line.len() > budget {
            let rest = lines.len() - index;
            out.push_str(&format!("! +{rest} more source or checksum change(s)\n"));
            break;
        }
        out.push_str(line);
    }
    out
}

/// A patch summary whose lockfile sections are replaced by their dependency
/// description when shorter and whose large generated/snapshot sections fold to
/// one line, with supply-chain flags (within `budget` bytes) right after the
/// heading. Tries the compact diff tier first when it fits within `budget * 4`,
/// otherwise emits the file-grouped hunk index.
pub fn summarize(summary: &Summary, sections: &[Section], budget: usize) -> String {
    let flags = flag_lines(sections, budget);
    let max_bytes = budget.saturating_mul(4).max(budget);
    let section_cap = max_bytes.saturating_sub(flags.len() + 128);
    summary.render_diff_with(max_bytes, &flags, |path, first, last, default_len| {
        let section = sections
            .iter()
            .find(|s| s.path == path && s.first <= last && s.last >= first)?;
        let replacement = if !section.generated
            && section.head.len() + section.body.len() > section_cap
            && section_cap > section.head.len()
        {
            let mut trimmed = section.head.clone();
            for line in section.body.split_inclusive('\n') {
                if trimmed.len() + line.len() <= section_cap {
                    trimmed.push_str(line);
                } else {
                    break;
                }
            }
            trimmed
        } else {
            format!("{}{}", section.head, section.body)
        };
        if section.generated || default_len.is_none_or(|len| replacement.len() < len) {
            Some(replacement)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::Item;

    fn lock(packages: &[(&str, &str, &str, &[&str])]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version, checksum, deps) in packages {
            text.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n"
            ));
            if !deps.is_empty() {
                let deps: Vec<String> = deps.iter().map(|d| format!(" \"{d}\",\n")).collect();
                text.push_str(&format!("dependencies = [\n{}]\n", deps.concat()));
            }
        }
        text
    }

    #[test]
    fn changes_name_packages_links_and_flag_substitutions() {
        let old = lock(&[
            ("tokio", "1.40.0", "aa", &["mio"]),
            ("mio", "1.0.0", "bb", &[]),
            ("serde", "1.0.1", "cc", &[]),
            ("gone", "0.1.0", "dd", &[]),
        ]);
        let new = lock(&[
            ("tokio", "1.41.0", "ee", &["mio", "signal-hook-registry"]),
            ("mio", "1.0.0", "ff", &[]),
            ("serde", "1.0.1", "cc", &[]),
            ("signal-hook-registry", "1.4.2", "11", &[]),
        ]);
        let changes = compare(&old, &new).unwrap();
        let (head, body) = changes.render("Cargo.lock", 3, 40);
        let section = Section {
            path: "Cargo.lock".into(),
            first: 3,
            last: 40,
            head,
            flags: changes.flags,
            body,
            generated: false,
        };
        assert_eq!(
            section.text(),
            "Cargo.lock dependencies: 1 added, 1 removed, 1 updated, 1 with changed dependencies, 1 source or checksum change(s) [stdout:3-40]\n  \
             ! checksum changed on existing version mio 1.0.0: bb -> ff\n  \
             added: signal-hook-registry 1.4.2\n  removed: gone 0.1.0\n  \
             updated: tokio 1.40.0 -> 1.41.0\n  dependencies: tokio +signal-hook-registry\n"
        );
        // A new lockfile lists every package as added; a reformat changes none.
        let (head, _) = compare("", &new).unwrap().render("Cargo.lock", 1, 9);
        assert!(head.contains("4 added"), "{head}");
        let (head, _) = compare(&new, &new).unwrap().render("Cargo.lock", 1, 9);
        assert!(head.contains("no package changes"), "{head}");
        assert!(compare("not toml [", &new).is_none());
    }

    #[test]
    fn hunk_summaries_describe_lock_sections_when_shorter() {
        let item =
            |name: &str, n: usize| Item::new(name, &format!("@@ -{n},7 +{n},8 @@ [[package]]"), n);
        let summary = Summary {
            kind: "diff".into(),
            items: vec![
                item("Cargo.lock", 5),
                item("Cargo.lock", 30),
                item("src/lib.rs", 50),
            ],
            outcomes: Vec::new(),
            ..Summary::default()
        };
        let section = |head: &str| Section {
            path: "Cargo.lock".into(),
            first: 1,
            last: 40,
            head: head.into(),
            flags: vec!["source changed on existing version x 1.0.0: a -> b".into()],
            body: "  added: y 1.0.0\n".into(),
            generated: false,
        };
        assert_eq!(
            summarize(
                &summary,
                &[section("Cargo.lock dependencies: 1 added\n")],
                4096
            ),
            "3 diff section(s)\n! Cargo.lock: source changed on existing version x 1.0.0: a -> b\n\
             Cargo.lock dependencies: 1 added\n  added: y 1.0.0\n\
             src/lib.rs @@ -50,7 +50,8 @@ [[package]] [stdout:50-50]\n"
        );
        // A description longer than the hunk lines it replaces leaves them.
        let long = format!("Cargo.lock dependencies: {}\n", "x".repeat(200));
        assert!(summarize(&summary, &[section(&long)], 4096).contains("Cargo.lock @@ -30,7"));
    }

    #[test]
    fn only_patch_producing_commands_apply() {
        for (words, applies_to) in [
            (&["git", "diff", "HEAD~1"][..], true),
            (&["git", "--no-pager", "show"][..], true),
            (&["git", "-P", "diff"][..], true),
            (&["git", "--no-optional-locks", "show"][..], true),
            (&["git", "-c", "color.ui=never", "diff"][..], true),
            (&["git", "log", "-p"][..], true),
            (&["git", "log", "--patch", "-3"][..], true),
            (&["git", "log", "-U1", "HEAD~2..HEAD"][..], true),
            (&["gh", "pr", "diff", "42"][..], true),
            (&["glab", "mr", "diff", "17"][..], true),
            (&["git", "log", "--oneline"][..], false),
            (&["git", "log", "--", "-p"][..], false),
            (&["git", "-C", "elsewhere", "diff"][..], false),
            (&["git", "-Celsewhere", "diff"][..], false),
            (&["git", "-c", "x=y", "--git-dir=.git2", "diff"][..], false),
            (
                &["env", "LC_ALL=C", "git", "-C", "elsewhere", "show"][..],
                false,
            ),
            // After the subcommand, `-C` is copy detection.
            (&["git", "diff", "-C", "HEAD~1"][..], true),
            (&["git", "diff", "-C50%"][..], true),
            (&["git", "log", "-p", "-C"][..], true),
            (&["git", "show", "HEAD:Cargo.lock"][..], false),
            (&["gh", "pr", "view", "42"][..], false),
            (&["glab", "mr", "view", "17"][..], false),
            (&["cargo", "diff"][..], false),
        ] {
            assert_eq!(applies(words), applies_to, "{words:?}");
        }
    }

    /// A lockfile of `(name, version, source)` packages.
    fn sourced(packages: &[(&str, &str, &str)]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version, source) in packages {
            text.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{source}\"\n"
            ));
        }
        text
    }

    #[test]
    fn each_source_of_a_version_is_compared() {
        let (reg, a, b) = ("registry+r", "git+a", "git+b");
        let flags = |old: &[(&str, &str, &str)], new: &[(&str, &str, &str)]| {
            compare(&sourced(old), &sourced(new)).unwrap().flags
        };
        // One of two sources of a version swapped for another, one added and one
        // removed.
        assert_eq!(
            flags(
                &[("foo", "1.0.0", a), ("foo", "1.0.0", reg)],
                &[("foo", "1.0.0", b), ("foo", "1.0.0", reg)]
            ),
            ["source changed on existing version foo 1.0.0: git+a -> git+b"]
        );
        assert_eq!(
            flags(
                &[("foo", "1.0.0", reg)],
                &[("foo", "1.0.0", b), ("foo", "1.0.0", reg)]
            ),
            ["source added to existing version foo 1.0.0: git+b"]
        );
        assert_eq!(
            flags(
                &[("foo", "1.0.0", a), ("foo", "1.0.0", reg)],
                &[("foo", "1.0.0", reg)]
            ),
            ["source removed from existing version foo 1.0.0: git+a"]
        );
        // A new version locked from two sources names both.
        let changes = compare(
            &sourced(&[("foo", "1.0.0", reg)]),
            &sourced(&[("foo", "2.0.0", a), ("foo", "2.0.0", reg)]),
        )
        .unwrap();
        assert_eq!(
            (changes.added, changes.removed, changes.flags.len()),
            (
                vec![
                    "foo 2.0.0 (git+a)".to_owned(),
                    "foo 2.0.0 (registry+r)".to_owned()
                ],
                vec!["foo 1.0.0".to_owned()],
                0
            )
        );
        // A package locked twice from one source is not read.
        let twice = sourced(&[("foo", "1.0.0", reg), ("foo", "1.0.0", reg)]);
        assert!(compare(&twice, &twice).is_none());
    }

    #[test]
    fn flag_lines_keep_the_first_and_count_the_rest_past_their_budget() {
        let section = |path: &str, flags: &[&str]| Section {
            path: path.into(),
            first: 1,
            last: 9,
            head: String::new(),
            flags: flags.iter().map(|f| f.to_string()).collect(),
            body: String::new(),
            generated: false,
        };
        let sections = [
            section(
                "Cargo.lock",
                &["checksum changed on existing version a 1.0.0: x -> y"],
            ),
            section("tool/Cargo.lock", &["one", "two"]),
        ];
        assert_eq!(
            flag_lines(&sections, 10),
            "! Cargo.lock: checksum changed on existing version a 1.0.0: x -> y\n\
             ! +2 more source or checksum change(s)\n"
        );
        assert_eq!(
            flag_lines(&sections, 4096),
            "! Cargo.lock: checksum changed on existing version a 1.0.0: x -> y\n\
             ! tool/Cargo.lock: one\n! tool/Cargo.lock: two\n"
        );
    }

    #[test]
    fn npm_uv_and_gosum_lockfiles_describe_changes_and_flag_substitutions() {
        let npm_old = r#"{
          "name": "app",
          "lockfileVersion": 3,
          "packages": {
            "": { "name": "app", "version": "1.0.0" },
            "node_modules/react": {
              "version": "18.2.0",
              "resolved": "https://registry.npmjs.org/react/-/react-18.2.0.tgz",
              "integrity": "sha512-oldreact",
              "dependencies": { "loose-envify": "^1.1.0" }
            },
            "node_modules/loose-envify": {
              "version": "1.4.0",
              "resolved": "https://registry.npmjs.org/loose-envify/-/loose-envify-1.4.0.tgz",
              "integrity": "sha512-aaa"
            },
            "node_modules/legacy": {
              "version": "0.1.0",
              "resolved": "https://registry.npmjs.org/legacy/-/legacy-0.1.0.tgz",
              "integrity": "sha512-old"
            }
          }
        }"#;
        let npm_new = r#"{
          "name": "app",
          "lockfileVersion": 3,
          "packages": {
            "": { "name": "app", "version": "1.0.0" },
            "node_modules/react": {
              "version": "18.3.1",
              "resolved": "https://registry.npmjs.org/react/-/react-18.3.1.tgz",
              "integrity": "sha512-newreact",
              "dependencies": { "loose-envify": "^1.1.0" }
            },
            "node_modules/loose-envify": {
              "version": "1.4.0",
              "resolved": "https://registry.npmjs.org/loose-envify/-/loose-envify-1.4.0.tgz",
              "integrity": "sha512-tampered"
            },
            "node_modules/@types/node": {
              "version": "22.0.0",
              "resolved": "https://registry.npmjs.org/@types/node/-/node-22.0.0.tgz",
              "integrity": "sha512-types"
            }
          }
        }"#;
        let npm = compare_format(LockFormat::Npm, npm_old, npm_new).unwrap();
        let (head, body) = npm.render("package-lock.json", 1, 200);
        assert!(head.contains("1 added, 1 removed, 1 updated"), "{head}");
        assert!(head.contains("1 source or checksum change(s)"), "{head}");
        assert!(body.contains("added: @types/node 22.0.0"), "{body}");
        assert!(body.contains("removed: legacy 0.1.0"), "{body}");
        assert!(body.contains("updated: react 18.2.0 -> 18.3.1"), "{body}");
        assert_eq!(
            npm.flags,
            [
                "checksum changed on existing version loose-envify 1.4.0: sha512-aaa -> sha512-tampered"
            ]
        );

        let uv_old = concat!(
            "version = 1\n",
            "[[package]]\nname = \"httpx\"\nversion = \"0.27.0\"\n",
            "source = { registry = \"https://pypi.org/simple\" }\n",
            "dependencies = [{ name = \"anyio\" }]\n",
            "wheels = [{ url = \"u1\", hash = \"sha256:111\" }]\n",
            "[[package]]\nname = \"anyio\"\nversion = \"4.4.0\"\n",
            "source = { registry = \"https://pypi.org/simple\" }\n",
            "wheels = [{ url = \"u2\", hash = \"sha256:222\" }]\n",
        );
        let uv_new = concat!(
            "version = 1\n",
            "[[package]]\nname = \"httpx\"\nversion = \"0.28.1\"\n",
            "source = { registry = \"https://pypi.org/simple\" }\n",
            "dependencies = [{ name = \"anyio\" }, { name = \"idna\" }]\n",
            "wheels = [{ url = \"u3\", hash = \"sha256:333\" }]\n",
            "[[package]]\nname = \"anyio\"\nversion = \"4.4.0\"\n",
            "source = { registry = \"https://evil.example/simple\" }\n",
            "wheels = [{ url = \"u2\", hash = \"sha256:222\" }]\n",
            "[[package]]\nname = \"idna\"\nversion = \"3.10\"\n",
            "source = { registry = \"https://pypi.org/simple\" }\n",
        );
        let uv = compare_format(LockFormat::Uv, uv_old, uv_new).unwrap();
        let (head, body) = uv.render("uv.lock", 1, 150);
        assert!(
            head.contains("1 added, 1 updated, 1 with changed dependencies"),
            "{head}"
        );
        assert!(body.contains("added: idna 3.10"), "{body}");
        assert!(body.contains("updated: httpx 0.27.0 -> 0.28.1"), "{body}");
        assert!(body.contains("dependencies: httpx +idna"), "{body}");
        assert!(
            uv.flags[0].contains("source changed on existing version anyio 4.4.0"),
            "{:?}",
            uv.flags
        );

        let go_old = concat!(
            "github.com/pkg/errors v0.9.1 h1:oldzip=\n",
            "github.com/pkg/errors v0.9.1/go.mod h1:mod1=\n",
            "golang.org/x/sys v0.20.0 h1:sysold=\n",
        );
        let go_new = concat!(
            "github.com/pkg/errors v0.9.1 h1:newzip=\n",
            "github.com/pkg/errors v0.9.1/go.mod h1:mod1=\n",
            "golang.org/x/sys v0.25.0 h1:sysnew=\n",
            "golang.org/x/text v0.18.0 h1:txt=\n",
        );
        let gosum = compare_format(LockFormat::GoSum, go_old, go_new).unwrap();
        let (head, body) = gosum.render("go.sum", 1, 90);
        assert!(head.contains("1 added, 1 updated"), "{head}");
        assert!(body.contains("added: golang.org/x/text v0.18.0"), "{body}");
        assert!(
            body.contains("updated: golang.org/x/sys v0.20.0 -> v0.25.0"),
            "{body}"
        );
        assert!(
            gosum.flags[0]
                .contains("checksum changed on existing version github.com/pkg/errors v0.9.1"),
            "{:?}",
            gosum.flags
        );
        assert!(compare_format(LockFormat::GoSum, "not a go.sum line", go_new).is_none());
    }

    #[test]
    fn yarn_pnpm_and_bun_lockfiles_describe_changes_and_flag_substitutions() {
        // Yarn Classic v1
        let yarn_v1_old = concat!(
            "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n",
            "# yarn lockfile v1\n\n",
            "\"lodash@^4.17.20\", lodash@^4.17.21:\n",
            "  version \"4.17.21\"\n",
            "  resolved \"https://registry.yarnpkg.com/lodash/-/lodash-4.17.21.tgz#aaa\"\n",
            "  integrity sha512-oldlodash\n\n",
            "react@^18.2.0:\n",
            "  version \"18.2.0\"\n",
            "  resolved \"https://registry.yarnpkg.com/react/-/react-18.2.0.tgz#bbb\"\n",
            "  integrity sha512-react182\n",
            "  dependencies:\n",
            "    loose-envify \"^1.1.0\"\n\n",
            "old-pkg@^0.1.0:\n",
            "  version \"0.1.0\"\n",
            "  resolved \"https://registry.yarnpkg.com/old-pkg/-/old-pkg-0.1.0.tgz\"\n",
            "  integrity sha512-oldpkg\n",
        );
        let yarn_v1_new = concat!(
            "# yarn lockfile v1\n\n",
            "\"lodash@^4.17.20\", lodash@^4.17.21:\n",
            "  version \"4.17.21\"\n",
            "  resolved \"https://registry.yarnpkg.com/lodash/-/lodash-4.17.21.tgz#aaa\"\n",
            "  integrity sha512-tampered\n\n",
            "react@^18.3.0:\n",
            "  version \"18.3.1\"\n",
            "  resolved \"https://registry.yarnpkg.com/react/-/react-18.3.1.tgz#ccc\"\n",
            "  integrity sha512-react183\n",
            "  dependencies:\n",
            "    loose-envify \"^1.1.0\"\n",
            "    scheduler \"^0.23.0\"\n\n",
            "\"@types/node@^22.0.0\":\n",
            "  version \"22.0.0\"\n",
            "  resolved \"https://registry.yarnpkg.com/@types/node/-/node-22.0.0.tgz\"\n",
            "  integrity sha512-types\n",
        );
        let y1 = compare_format(LockFormat::Yarn, yarn_v1_old, yarn_v1_new).unwrap();
        let (head, body) = y1.render("yarn.lock", 1, 200);
        assert!(
            head.contains("1 added, 1 removed, 1 updated, 1 with changed dependencies"),
            "{head}"
        );
        assert!(body.contains("added: @types/node 22.0.0"), "{body}");
        assert!(body.contains("removed: old-pkg 0.1.0"), "{body}");
        assert!(body.contains("updated: react 18.2.0 -> 18.3.1"), "{body}");
        assert!(body.contains("dependencies: react +scheduler"), "{body}");
        assert_eq!(
            y1.flags,
            [
                "checksum changed on existing version lodash 4.17.21: sha512-oldlodash -> sha512-tampered"
            ]
        );
        assert!(compare_format(LockFormat::Yarn, "not a yarn stanza", yarn_v1_new).is_none());

        // Yarn Berry v2+ YAML
        let berry_old = concat!(
            "__metadata:\n",
            "  version: 8\n",
            "  cacheKey: 10c0\n\n",
            "\"@scope/pkg@npm:^1.0.0\":\n",
            "  version: 1.0.0\n",
            "  resolution: \"@scope/pkg@npm:1.0.0\"\n",
            "  checksum: 10c0/aaa\n",
            "  dependencies:\n",
            "    dep-a: \"npm:^1.0.0\"\n",
        );
        let berry_new = concat!(
            "__metadata:\n",
            "  version: 8\n",
            "  cacheKey: 10c0\n\n",
            "\"@scope/pkg@npm:^1.0.0\":\n",
            "  version: 1.0.0\n",
            "  resolution: \"@scope/pkg@npm:1.0.0\"\n",
            "  checksum: 10c0/bbb\n",
            "  dependencies:\n",
            "    dep-a: \"npm:^1.0.0\"\n",
            "    dep-b: \"npm:^2.0.0\"\n",
        );
        let yb = compare_format(LockFormat::Yarn, berry_old, berry_new).unwrap();
        assert_eq!(
            yb.flags,
            ["checksum changed on existing version @scope/pkg 1.0.0: 10c0/aaa -> 10c0/bbb"]
        );
        assert_eq!(yb.links, ["@scope/pkg +dep-b"]);

        // pnpm-lock.yaml v9 (`packages:` + `snapshots:`)
        let pnpm_old = concat!(
            "lockfileVersion: '9.0'\n\n",
            "packages:\n",
            "  zod@3.23.0:\n",
            "    resolution: {integrity: sha512-zodold}\n",
            "  '@scope/core@1.2.0':\n",
            "    resolution: {integrity: sha512-core1}\n\n",
            "snapshots:\n",
            "  zod@3.23.0: {}\n",
            "  '@scope/core@1.2.0':\n",
            "    dependencies:\n",
            "      zod: 3.23.0\n",
        );
        let pnpm_new = concat!(
            "lockfileVersion: '9.0'\n\n",
            "packages:\n",
            "  zod@3.23.8:\n",
            "    resolution: {integrity: sha512-zodnew}\n",
            "  '@scope/core@1.2.0':\n",
            "    resolution: {integrity: sha512-coretampered}\n",
            "  ms@2.1.3:\n",
            "    resolution: {integrity: sha512-ms}\n\n",
            "snapshots:\n",
            "  zod@3.23.8: {}\n",
            "  '@scope/core@1.2.0':\n",
            "    dependencies:\n",
            "      zod: 3.23.8\n",
            "      ms: 2.1.3\n",
        );
        let pnpm = compare_format(LockFormat::Pnpm, pnpm_old, pnpm_new).unwrap();
        let (head, body) = pnpm.render("pnpm-lock.yaml", 1, 180);
        assert!(
            head.contains("1 added, 1 updated, 1 with changed dependencies"),
            "{head}"
        );
        assert!(body.contains("added: ms 2.1.3"), "{body}");
        assert!(body.contains("updated: zod 3.23.0 -> 3.23.8"), "{body}");
        assert!(body.contains("dependencies: @scope/core +ms"), "{body}");
        assert_eq!(
            pnpm.flags,
            [
                "checksum changed on existing version @scope/core 1.2.0: sha512-core1 -> sha512-coretampered"
            ]
        );
        assert!(compare_format(LockFormat::Pnpm, "random: yaml\n", pnpm_new).is_none());

        // bun.lock (JSONC with trailing commas)
        let bun_old = r#"{
          "lockfileVersion": 1,
          "packages": {
            "app": ["app@workspace:.", {}],
            "hono": ["hono@4.6.0", "", { "dependencies": { "a": "^1.0.0" } }, "sha512-hono1"],
            "a": ["a@1.0.0", "", {}, "sha512-a1"],
          },
        }"#;
        let bun_new = r#"{
          "lockfileVersion": 1,
          "packages": {
            "app": ["app@workspace:.", {}],
            "hono": ["hono@4.7.0", "", { "dependencies": { "a": "^1.0.0", "b": "^2.0.0" } }, "sha512-hono2"],
            "a": ["a@1.0.0", "", {}, "sha512-a-tampered"],
            "b": ["b@2.0.0", "", {}, "sha512-b1"],
          },
        }"#;
        let bun = compare_format(LockFormat::Bun, bun_old, bun_new).unwrap();
        let (head, body) = bun.render("bun.lock", 1, 120);
        assert!(
            head.contains("1 added, 1 updated, 1 with changed dependencies"),
            "{head}"
        );
        assert!(body.contains("added: b 2.0.0"), "{body}");
        assert!(body.contains("updated: hono 4.6.0 -> 4.7.0"), "{body}");
        assert!(body.contains("dependencies: hono +b"), "{body}");
        assert_eq!(
            bun.flags,
            ["checksum changed on existing version a 1.0.0: sha512-a1 -> sha512-a-tampered"]
        );
    }

    #[test]
    fn poetry_gemfile_composer_flake_swift_and_mix_lockfiles_describe_changes_and_flag_substitutions()
     {
        // 1. poetry.lock
        let poetry_old = concat!(
            "[[package]]\nname = \"httpx\"\nversion = \"0.27.0\"\n",
            "files = [{file = \"httpx-0.27.0.whl\", hash = \"sha256:aaa\"}]\n",
            "[package.dependencies]\nanyio = \"*\"\n\n",
            "[[package]]\nname = \"anyio\"\nversion = \"4.4.0\"\n",
            "files = [{file = \"anyio-4.4.0.whl\", hash = \"sha256:bbb\"}]\n",
            "[package.source]\ntype = \"legacy\"\nurl = \"https://pypi.org/simple\"\n\n",
            "[[package]]\nname = \"legacy\"\nversion = \"0.1.0\"\n",
            "[metadata]\nlock-version = \"2.0\"\n",
        );
        let poetry_new = concat!(
            "[[package]]\nname = \"httpx\"\nversion = \"0.28.0\"\n",
            "files = [{file = \"httpx-0.28.0.whl\", hash = \"sha256:ccc\"}]\n",
            "[package.dependencies]\nanyio = \"*\"\nidna = \"*\"\n\n",
            "[[package]]\nname = \"anyio\"\nversion = \"4.4.0\"\n",
            "files = [{file = \"anyio-4.4.0.whl\", hash = \"sha256:tampered\"}]\n",
            "[package.source]\ntype = \"legacy\"\nurl = \"https://evil.example/simple\"\n\n",
            "[[package]]\nname = \"idna\"\nversion = \"3.10\"\n",
            "[metadata]\nlock-version = \"2.0\"\n",
        );
        let poetry = compare_format(LockFormat::Poetry, poetry_old, poetry_new).unwrap();
        let (head, body) = poetry.render("poetry.lock", 1, 120);
        assert!(
            head.contains("1 added, 1 removed, 1 updated, 1 with changed dependencies, 2 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: idna 3.10"), "{body}");
        assert!(body.contains("removed: legacy 0.1.0"), "{body}");
        assert!(body.contains("updated: httpx 0.27.0 -> 0.28.0"), "{body}");
        assert!(body.contains("dependencies: httpx +idna"), "{body}");
        assert!(
            poetry
                .flags
                .iter()
                .any(|f| f.contains("source changed on existing version anyio 4.4.0")),
            "{:?}",
            poetry.flags
        );
        assert!(
            poetry
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version anyio 4.4.0")),
            "{:?}",
            poetry.flags
        );
        assert!(compare_format(LockFormat::Poetry, "not = [toml", poetry_new).is_none());

        // 2. Gemfile.lock
        let gem_old = concat!(
            "GIT\n  remote: https://github.com/org/mygem.git\n  revision: aaaa1111\n  specs:\n    mygem (1.0.0)\n\n",
            "GEM\n  remote: https://rubygems.org/\n  specs:\n",
            "    rack (3.0.10)\n",
            "    rails (7.1.0)\n      rack (>= 3.0)\n",
            "    old_gem (0.9.0)\n\n",
            "CHECKSUMS\n  rack (3.0.10) sha256=oldrack\n\n",
            "BUNDLED WITH\n   2.5.10\n",
        );
        let gem_new = concat!(
            "GIT\n  remote: https://github.com/org/mygem.git\n  revision: bbbb2222\n  specs:\n    mygem (1.0.0)\n\n",
            "GEM\n  remote: https://rubygems.org/\n  specs:\n",
            "    rack (3.0.10)\n",
            "    rails (7.2.0)\n      rack (>= 3.0)\n      zeitwerk (~> 2.6)\n",
            "    zeitwerk (2.6.18)\n\n",
            "CHECKSUMS\n  rack (3.0.10) sha256=tamperedrack\n\n",
            "BUNDLED WITH\n   2.5.10\n",
        );
        let gem = compare_format(LockFormat::Gemfile, gem_old, gem_new).unwrap();
        let (head, body) = gem.render("Gemfile.lock", 1, 90);
        assert!(
            head.contains("1 added, 1 removed, 1 updated, 1 with changed dependencies, 2 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: zeitwerk 2.6.18"), "{body}");
        assert!(body.contains("removed: old_gem 0.9.0"), "{body}");
        assert!(body.contains("updated: rails 7.1.0 -> 7.2.0"), "{body}");
        assert!(body.contains("dependencies: rails +zeitwerk"), "{body}");
        assert!(
            gem.flags
                .iter()
                .any(|f| f.contains("source changed on existing version mygem 1.0.0")),
            "{:?}",
            gem.flags
        );
        assert!(
            gem.flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version rack 3.0.10")),
            "{:?}",
            gem.flags
        );
        assert!(compare_format(LockFormat::Gemfile, "random text\n", gem_new).is_none());

        // 3. composer.lock
        let composer_old = r#"{
          "content-hash": "111",
          "packages": [
            {
              "name": "symfony/console",
              "version": "v6.4.8",
              "source": { "type": "git", "url": "https://github.com/symfony/console.git", "reference": "ref1" },
              "dist": { "type": "zip", "url": "https://api.github.com/repos/symfony/console/zipball/ref1", "reference": "ref1", "shasum": "sha1" },
              "require": { "php": ">=8.1", "symfony/string": "^6.0" }
            },
            {
              "name": "symfony/string",
              "version": "v6.4.8",
              "dist": { "type": "zip", "url": "https://dist.example/string.zip", "reference": "refa", "shasum": "goodsha" }
            }
          ],
          "packages-dev": [
            { "name": "phpunit/phpunit", "version": "10.5.0" }
          ]
        }"#;
        let composer_new = r#"{
          "content-hash": "222",
          "packages": [
            {
              "name": "symfony/console",
              "version": "v6.4.12",
              "source": { "type": "git", "url": "https://github.com/symfony/console.git", "reference": "ref2" },
              "dist": { "type": "zip", "url": "https://api.github.com/repos/symfony/console/zipball/ref2", "reference": "ref2", "shasum": "sha2" },
              "require": { "php": ">=8.1", "symfony/string": "^6.0", "psr/log": "^3.0" }
            },
            {
              "name": "symfony/string",
              "version": "v6.4.8",
              "dist": { "type": "zip", "url": "https://dist.example/string.zip", "reference": "refa", "shasum": "evilsha" }
            },
            { "name": "psr/log", "version": "3.0.2" }
          ],
          "packages-dev": []
        }"#;
        let comp = compare_format(LockFormat::Composer, composer_old, composer_new).unwrap();
        let (head, body) = comp.render("composer.lock", 1, 200);
        assert!(
            head.contains("1 added, 1 removed, 1 updated, 1 with changed dependencies, 1 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: psr/log 3.0.2"), "{body}");
        assert!(body.contains("removed: phpunit/phpunit 10.5.0"), "{body}");
        assert!(
            body.contains("updated: symfony/console v6.4.8 -> v6.4.12"),
            "{body}"
        );
        assert!(
            body.contains("dependencies: symfony/console +psr/log"),
            "{body}"
        );
        assert!(
            comp.flags[0].contains("checksum changed on existing version symfony/string v6.4.8"),
            "{:?}",
            comp.flags
        );

        // 4. flake.lock
        let flake_old = r#"{
          "nodes": {
            "nixpkgs": {
              "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "111111111111aaaa", "narHash": "sha256-old=" }
            },
            "flake-utils": {
              "locked": { "type": "github", "owner": "numtide", "repo": "flake-utils", "rev": "222222222222bbbb", "narHash": "sha256-fu1=" }
            },
            "root": { "inputs": { "nixpkgs": "nixpkgs", "flake-utils": "flake-utils" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let flake_new = r#"{
          "nodes": {
            "nixpkgs": {
              "locked": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "333333333333cccc", "narHash": "sha256-new=" }
            },
            "flake-utils": {
              "locked": { "type": "github", "owner": "numtide", "repo": "flake-utils", "rev": "222222222222bbbb", "narHash": "sha256-tampered=" }
            },
            "systems": {
              "locked": { "type": "github", "owner": "nix-systems", "repo": "default", "rev": "444444444444dddd", "narHash": "sha256-sys=" }
            },
            "root": { "inputs": { "nixpkgs": "nixpkgs", "flake-utils": "flake-utils", "systems": "systems" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let flake = compare_format(LockFormat::Flake, flake_old, flake_new).unwrap();
        let (head, body) = flake.render("flake.lock", 1, 80);
        assert!(
            head.contains("1 added, 1 updated, 1 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: systems 444444444444"), "{body}");
        assert!(
            body.contains("updated: nixpkgs 111111111111 -> 333333333333"),
            "{body}"
        );
        assert!(
            flake.flags[0]
                .contains("checksum changed on existing version flake-utils 222222222222"),
            "{:?}",
            flake.flags
        );

        // 5. Package.resolved (v2 and v1)
        let swift_old = r#"{
          "pins": [
            {
              "identity": "swift-argument-parser",
              "kind": "remoteSourceControl",
              "location": "https://github.com/apple/swift-argument-parser.git",
              "state": { "revision": "aaaa1111", "version": "1.4.0" }
            },
            {
              "identity": "swift-log",
              "kind": "remoteSourceControl",
              "location": "https://github.com/apple/swift-log.git",
              "state": { "revision": "bbbb1111", "version": "1.5.4" }
            }
          ],
          "version": 2
        }"#;
        let swift_new = r#"{
          "pins": [
            {
              "identity": "swift-argument-parser",
              "kind": "remoteSourceControl",
              "location": "https://github.com/apple/swift-argument-parser.git",
              "state": { "revision": "aaaa2222", "version": "1.5.0" }
            },
            {
              "identity": "swift-log",
              "kind": "remoteSourceControl",
              "location": "https://github.com/apple/swift-log.git",
              "state": { "revision": "evil9999", "version": "1.5.4" }
            },
            {
              "identity": "swift-nio",
              "kind": "remoteSourceControl",
              "location": "https://github.com/apple/swift-nio.git",
              "state": { "revision": "cccc1111", "version": "2.70.0" }
            }
          ],
          "version": 2
        }"#;
        let swift = compare_format(LockFormat::SwiftResolved, swift_old, swift_new).unwrap();
        let (head, body) = swift.render("Package.resolved", 1, 90);
        assert!(
            head.contains("1 added, 1 updated, 1 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: swift-nio 2.70.0"), "{body}");
        assert!(
            body.contains("updated: swift-argument-parser 1.4.0 -> 1.5.0"),
            "{body}"
        );
        assert!(
            swift.flags[0].contains("checksum changed on existing version swift-log 1.5.4"),
            "{:?}",
            swift.flags
        );
        // Swift v1 format works too
        let swift_v1 = r#"{
          "object": {
            "pins": [
              {
                "package": "swift-log",
                "repositoryURL": "https://evil.example/swift-log.git",
                "state": { "branch": null, "revision": "bbbb1111", "version": "1.5.4" }
              }
            ]
          },
          "version": 1
        }"#;
        let swift1 = compare_format(LockFormat::SwiftResolved, swift_old, swift_v1).unwrap();
        assert!(
            swift1
                .flags
                .iter()
                .any(|f| f.contains("source changed on existing version swift-log 1.5.4")),
            "{:?}",
            swift1.flags
        );

        // 6. mix.lock
        let mix_old = r#"%{
  "jason": {:hex, :jason, "1.4.1", "aaa111", [:mix], [], "hexpm", "aaa222"},
  "plug": {:hex, :plug, "1.16.0", "bbb111", [:mix], [{:mime, "~> 2.0", [hex: :mime, repo: "hexpm", optional: false]}], "hexpm", "bbb222"},
  "old_dep": {:hex, :old_dep, "0.1.0", "ccc111", [:mix], [], "hexpm"},
}"#;
        let mix_new = r#"%{
  "jason": {:hex, :jason, "1.4.1", "aaa111", [:mix], [], "hexpm", "tampered999"},
  "plug": {:hex, :plug, "1.16.1", "bbb333", [:mix], [{:mime, "~> 2.0", [hex: :mime, repo: "hexpm", optional: false]}, {:plug_crypto, "~> 2.0", [hex: :plug_crypto, repo: "hexpm", optional: false]}], "hexpm", "bbb444"},
  "plug_crypto": {:hex, :plug_crypto, "2.1.0", "ddd111", [:mix], [], "hexpm", "ddd222"},
}"#;
        let mix = compare_format(LockFormat::Mix, mix_old, mix_new).unwrap();
        let (head, body) = mix.render("mix.lock", 1, 50);
        assert!(
            head.contains("1 added, 1 removed, 1 updated, 1 with changed dependencies, 1 source or checksum change(s)"),
            "{head}"
        );
        assert!(body.contains("added: plug_crypto 2.1.0"), "{body}");
        assert!(body.contains("removed: old_dep 0.1.0"), "{body}");
        assert!(body.contains("updated: plug 1.16.0 -> 1.16.1"), "{body}");
        assert!(body.contains("dependencies: plug +plug_crypto"), "{body}");
        assert!(
            mix.flags[0].contains("checksum changed on existing version jason 1.4.1"),
            "{:?}",
            mix.flags
        );
        assert!(compare_format(LockFormat::Mix, "not elixir", mix_new).is_none());
    }

    #[test]
    fn remote_hunk_fallback_and_generated_file_folding_work_without_local_blobs() {
        let dir = tempfile::TempDir::new().unwrap();
        // Remote patch with nonexistent blob ids: hunk fallback extracts package
        // updates and supply-chain checksum changes for Cargo.lock and go.sum.
        let mut snap_added = String::new();
        for i in 0..40 {
            snap_added.push_str(&format!("+snapshot line {i}\n"));
        }
        let remote_patch = format!(
            concat!(
                "diff --git a/Cargo.lock b/Cargo.lock\n",
                "index deadbeef..cafebabe 100644\n",
                "--- a/Cargo.lock\n",
                "+++ b/Cargo.lock\n",
                "@@ -10,9 +10,9 @@\n",
                " [[package]]\n",
                " name = \"tokio\"\n",
                "-version = \"1.40.0\"\n",
                "+version = \"1.41.0\"\n",
                " source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                "-checksum = \"aa\"\n",
                "+checksum = \"bb\"\n",
                " dependencies = [\n",
                "  \"mio\",\n",
                "@@ -40,6 +40,6 @@\n",
                " [[package]]\n",
                " name = \"mio\"\n",
                " version = \"1.0.0\"\n",
                " source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                "-checksum = \"111\"\n",
                "+checksum = \"tampered\"\n",
                "diff --git a/go.sum b/go.sum\n",
                "index 1234567..7654321 100644\n",
                "--- a/go.sum\n",
                "+++ b/go.sum\n",
                "@@ -1,2 +1,3 @@\n",
                " github.com/pkg/errors v0.9.1/go.mod h1:mod1=\n",
                "-github.com/pkg/errors v0.9.1 h1:oldzip=\n",
                "+github.com/pkg/errors v0.9.1 h1:evilzip=\n",
                "+golang.org/x/text v0.18.0 h1:txt=\n",
                "diff --git a/tests/ui.snap b/tests/ui.snap\n",
                "index 1111111..2222222 100644\n",
                "--- a/tests/ui.snap\n",
                "+++ b/tests/ui.snap\n",
                "@@ -1,2 +1,42 @@\n",
                " header\n",
                "{}",
                "diff --git a/tests/tiny.snap b/tests/tiny.snap\n",
                "index 3333333..4444444 100644\n",
                "--- a/tests/tiny.snap\n",
                "+++ b/tests/tiny.snap\n",
                "@@ -1,2 +1,2 @@\n",
                "-old\n",
                "+new\n",
            ),
            snap_added
        );
        let found = sections(&remote_patch, dir.path());
        // Cargo.lock, go.sum, and the 40-line ui.snap are found; tiny.snap (<= 25 lines) is not folded.
        assert_eq!(
            found.len(),
            3,
            "{}",
            found
                .iter()
                .map(|s| s.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert_eq!(found[0].path, "Cargo.lock");
        assert!(
            found[0].body.contains("updated: tokio 1.40.0 -> 1.41.0"),
            "{}",
            found[0].text()
        );
        assert!(
            found[0]
                .flags
                .iter()
                .any(|f| f
                    .contains("checksum changed on existing version mio 1.0.0: 111 -> tampered")),
            "{:?}",
            found[0].flags
        );
        assert_eq!(found[1].path, "go.sum");
        assert!(
            found[1].body.contains("added: golang.org/x/text v0.18.0"),
            "{}",
            found[1].text()
        );
        assert!(
            found[1]
                .flags
                .iter()
                .any(|f| f
                    .contains("checksum changed on existing version github.com/pkg/errors v0.9.1")),
            "{:?}",
            found[1].flags
        );
        assert_eq!(found[2].path, "tests/ui.snap");
        assert!(found[2].generated);
        assert!(
            found[2]
                .head
                .starts_with("=== tests/ui.snap (generated, +40 -0) [stdout:"),
            "{}",
            found[2].head
        );

        // Generated-path matcher covers all documented patterns and ignores ordinary code,
        // plain SVGs, and `.terraform.lock.hcl` (which now uses `LockFormat::Terraform`).
        for path in [
            "a/b.snap",
            "tests/out.snap.new",
            "dist/app.min.js",
            "dist/site.min.css",
            "proto/api.pb.go",
            "proto/service_grpc.pb.go",
            "proto/api.pb.rs",
            "web/proto/api.pb.ts",
            "web/proto/api.pb.js",
            "cpp/proto/api.pb.cc",
            "cpp/proto/api.pb.h",
            "src/schema.generated.ts",
            "proto/api_pb2.py",
            "proto/api_pb2_grpc.py",
            "proto/api_pb2.pyi",
            "pkg/api.gen.go",
            "web/api.gen.ts",
            "src/api.gen.rs",
            "web/queries.graphql.ts",
            "dist/index.d.ts.map",
            "dist/bundle.js.map",
            "dist/site.css.map",
            "lib/model.g.dart",
            "lib/model.freezed.dart",
            "ui/Form1.Designer.cs",
            "obj/App.g.cs",
            "obj/MainWindow.g.i.cs",
        ] {
            assert!(is_generated_path(path), "{path}");
        }
        for code in [
            "src/lib.rs",
            "src/app.js",
            "src/api.go",
            "tests/test.py",
            "assets/icon.svg",
            "ui/Form1.cs",
            "infra/main.tf",
            ".terraform.lock.hcl",
            "infra/prod/.terraform.lock.hcl",
            "src/graphql.ts",
            "src/map.js",
            "src/gen.go",
        ] {
            assert!(!is_generated_path(code), "{code}");
        }
        assert!(is_svg_path("assets/icon.svg"));
        assert!(is_svg_path("assets/LOGO.SVG"));
        assert!(!is_svg_path("assets/icon.png"));
    }

    #[test]
    fn expanded_generated_paths_and_large_svg_threshold_fold_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let mut big_svg_lines = String::new();
        for i in 0..105 {
            big_svg_lines.push_str(&format!("+<path d=\"M{i} 0 L{i} 10\"/>\n"));
        }
        let mut small_svg_lines = String::new();
        for i in 0..40 {
            small_svg_lines.push_str(&format!("+<path d=\"M{i} 0 L{i} 5\"/>\n"));
        }
        let mut grpc_lines = String::new();
        for i in 0..30 {
            grpc_lines.push_str(&format!("+    # generated stub line {i:02}\n"));
        }
        let patch = format!(
            concat!(
                "diff --git a/proto/api_pb2_grpc.py b/proto/api_pb2_grpc.py\n",
                "index 111..222 100644\n",
                "--- a/proto/api_pb2_grpc.py\n",
                "+++ b/proto/api_pb2_grpc.py\n",
                "@@ -1,1 +1,31 @@\n",
                " class ApiServicer(object):\n",
                "{}",
                "diff --git a/assets/icon.svg b/assets/icon.svg\n",
                "index 333..444 100644\n",
                "--- a/assets/icon.svg\n",
                "+++ b/assets/icon.svg\n",
                "@@ -1,1 +1,41 @@\n",
                " <svg>\n",
                "{}",
                "diff --git a/assets/diagram.svg b/assets/diagram.svg\n",
                "index 555..666 100644\n",
                "--- a/assets/diagram.svg\n",
                "+++ b/assets/diagram.svg\n",
                "@@ -1,2 +1,106 @@\n",
                "-<old/>\n",
                "{}",
            ),
            grpc_lines, small_svg_lines, big_svg_lines
        );
        let found = sections(&patch, dir.path());
        // `api_pb2_grpc.py` (>25 lines) and `diagram.svg` (+105 -1 = 106 > 100 changed lines) fold;
        // `icon.svg` (+40 -0 <= 100 changed lines) must NOT fold!
        assert_eq!(
            found.len(),
            2,
            "{:?}",
            found.iter().map(|s| &s.path).collect::<Vec<_>>()
        );
        assert_eq!(found[0].path, "proto/api_pb2_grpc.py");
        assert!(found[0].generated);
        assert_eq!(
            found[0].head,
            "=== proto/api_pb2_grpc.py (generated, +30 -0) [stdout:1-36]\n"
        );
        assert_eq!(found[1].path, "assets/diagram.svg");
        assert!(found[1].generated);
        assert_eq!(
            found[1].head,
            "=== assets/diagram.svg (generated, +105 -1) [stdout:83-193]\n"
        );
    }

    #[test]
    fn all_twenty_two_lockfile_formats_recognized() {
        let cases = [
            ("Cargo.lock", LockFormat::Cargo),
            ("web/package-lock.json", LockFormat::Npm),
            ("web/npm-shrinkwrap.json", LockFormat::Npm),
            ("yarn.lock", LockFormat::Yarn),
            ("pnpm-lock.yaml", LockFormat::Pnpm),
            ("bun.lock", LockFormat::Bun),
            ("uv.lock", LockFormat::Uv),
            ("go.sum", LockFormat::GoSum),
            ("go.work.sum", LockFormat::GoSum),
            ("poetry.lock", LockFormat::Poetry),
            ("Gemfile.lock", LockFormat::Gemfile),
            ("composer.lock", LockFormat::Composer),
            ("flake.lock", LockFormat::Flake),
            ("ios/Package.resolved", LockFormat::SwiftResolved),
            ("mix.lock", LockFormat::Mix),
            ("app/pubspec.lock", LockFormat::Pubspec),
            ("gradle.lockfile", LockFormat::Gradle),
            ("buildscript-gradle.lockfile", LockFormat::Gradle),
            ("ios/Podfile.lock", LockFormat::Podfile),
            ("src/App/packages.lock.json", LockFormat::NuGet),
            ("Pipfile.lock", LockFormat::Pipfile),
            ("deno.lock", LockFormat::Deno),
            ("pdm.lock", LockFormat::Pdm),
            ("pixi.lock", LockFormat::Pixi),
            (".terraform.lock.hcl", LockFormat::Terraform),
            ("infra/prod/.terraform.lock.hcl", LockFormat::Terraform),
            ("conan.lock", LockFormat::Conan),
            ("native/conan.lock", LockFormat::Conan),
            ("renv.lock", LockFormat::Renv),
            ("analytics/renv.lock", LockFormat::Renv),
        ];
        let mut distinct = BTreeSet::new();
        for (path, expected) in cases {
            assert_eq!(LockFormat::of_path(path), Some(expected), "{path}");
            assert!(is_lockfile_path(path), "{path}");
            distinct.insert(format!("{expected:?}"));
        }
        assert_eq!(distinct.len(), 24);
        assert!(!is_lockfile_path("src/lib.rs"));
        assert!(!is_lockfile_path("gradle.lockfile.bak"));
    }

    #[test]
    fn pubspec_lock_full_hunk_and_tamper_detection() {
        let old = "\
# Generated by pub
packages:
  async:
    dependency: transitive
    description:
      name: async
      sha256: \"aaa111\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"2.11.0\"
  http:
    dependency: \"direct main\"
    description:
      name: http
      sha256: \"bbb222\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"1.2.1\"
  old_pkg:
    dependency: transitive
    description:
      name: old_pkg
      sha256: \"ccc333\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"0.9.0\"
  flutter:
    dependency: \"direct main\"
    description: flutter
    source: sdk
    version: \"0.0.0\"
sdks:
  dart: \">=3.2.0 <4.0.0\"
";
        let new = "\
# Generated by pub
packages:
  async:
    dependency: transitive
    description:
      name: async
      sha256: \"tampered\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"2.11.0\"
  http:
    dependency: \"direct main\"
    description:
      name: http
      sha256: \"bbb999\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"1.2.2\"
  path:
    dependency: \"direct main\"
    description:
      name: path
      sha256: \"ddd444\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"1.9.0\"
  flutter:
    dependency: \"direct main\"
    description: flutter
    source: sdk
    version: \"0.0.0\"
sdks:
  dart: \">=3.2.0 <4.0.0\"
";
        let changes = compare_format(LockFormat::Pubspec, old, new).unwrap();
        assert_eq!(changes.added, vec!["path 1.9.0"]);
        assert_eq!(changes.removed, vec!["old_pkg 0.9.0"]);
        assert_eq!(changes.updated, vec!["http 1.2.1 -> 1.2.2"]);
        assert!(
            changes.flags.iter().any(|f| f
                .contains("checksum changed on existing version async 2.11.0: aaa111 -> tampered")),
            "{:?}",
            changes.flags
        );
        assert!(pubspec_packages("not_a_pubspec: true\n").is_none());

        // Remote hunk fallback (no local git blobs) + byte-reduction check.
        let dir = tempfile::tempdir().unwrap();
        let mut hunk = String::from(concat!(
            "diff --git a/pubspec.lock b/pubspec.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/pubspec.lock\n",
            "+++ b/pubspec.lock\n",
            "@@ -2,20 +2,20 @@\n",
            " packages:\n",
        ));
        for i in 0..8 {
            hunk.push_str(&format!(
                concat!(
                    "-  pkg_{i:02}:\n",
                    "-    dependency: transitive\n",
                    "-    description:\n",
                    "-      name: pkg_{i:02}\n",
                    "-      sha256: \"old{i:02}\"\n",
                    "-      url: \"https://pub.dev\"\n",
                    "-    source: hosted\n",
                    "-    version: \"1.{i}.0\"\n",
                    "+  pkg_{i:02}:\n",
                    "+    dependency: transitive\n",
                    "+    description:\n",
                    "+      name: pkg_{i:02}\n",
                    "+      sha256: \"new{i:02}\"\n",
                    "+      url: \"https://pub.dev\"\n",
                    "+    source: hosted\n",
                    "+    version: \"1.{i}.1\"\n",
                ),
                i = i
            ));
        }
        let found = sections(&hunk, dir.path());
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(rendered.contains("8 updated"), "{rendered}");
        assert!(rendered.contains("pkg_00 1.0.0 -> 1.0.1"), "{rendered}");
        assert!(
            rendered.len() * 5 < hunk.len(),
            "raw={} rendered={}\n{rendered}",
            hunk.len(),
            rendered.len()
        );

        // Fail closed when hunk edits `sdks:` or lacks enclosing package header.
        let orphan = "\
diff --git a/pubspec.lock b/pubspec.lock
index 1111111..2222222 100644
--- a/pubspec.lock
+++ b/pubspec.lock
@@ -10,3 +10,3 @@
-      sha256: \"old\"
+      sha256: \"new\"
";
        assert!(sections(orphan, dir.path()).is_empty());
    }

    #[test]
    fn gradle_lockfile_full_hunk_and_variant_names() {
        let old = "\
# This is a Gradle generated file for dependency locking.
com.google.guava:guava:32.1.3-jre=compileClasspath,runtimeClasspath
org.slf4j:slf4j-api:2.0.12=compileClasspath
org.legacy:old-lib:1.0.0=runtimeClasspath
empty=annotationProcessor
";
        let new = "\
# This is a Gradle generated file for dependency locking.
com.google.guava:guava:32.1.3-jre=compileClasspath,runtimeClasspath,testCompileClasspath
org.slf4j:slf4j-api:2.0.13=compileClasspath
org.junit.jupiter:junit-jupiter-api:5.10.2=testCompileClasspath
empty=annotationProcessor
";
        let changes = compare_format(LockFormat::Gradle, old, new).unwrap();
        assert_eq!(
            changes.added,
            vec!["org.junit.jupiter:junit-jupiter-api 5.10.2"]
        );
        assert_eq!(changes.removed, vec!["org.legacy:old-lib 1.0.0"]);
        assert_eq!(
            changes.updated,
            vec!["org.slf4j:slf4j-api 2.0.12 -> 2.0.13"]
        );
        assert_eq!(
            changes.links,
            vec!["com.google.guava:guava +testCompileClasspath"]
        );
        assert!(gradle_packages("not valid gradle line\n").is_none());

        // Remote hunk fallback adding right below `#` header comments & `*-gradle.lockfile`.
        let dir = tempfile::tempdir().unwrap();
        let mut patch = String::from(concat!(
            "diff --git a/buildscript-gradle.lockfile b/buildscript-gradle.lockfile\n",
            "index 1111111..2222222 100644\n",
            "--- a/buildscript-gradle.lockfile\n",
            "+++ b/buildscript-gradle.lockfile\n",
            "@@ -1,4 +1,14 @@\n",
            " # This is a Gradle generated file for dependency locking.\n",
        ));
        for i in 0..10 {
            patch.push_str(&format!(
                "+com.example.longgroup.service:module-{i:02}:2.{i}.0=compileClasspath,runtimeClasspath,testCompileClasspath\n"
            ));
        }
        let found = sections(&patch, dir.path());
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(rendered.contains("10 added"), "{rendered}");
        assert!(
            rendered.len() * 2 < patch.len(),
            "raw={} rendered={}\n{rendered}",
            patch.len(),
            rendered.len()
        );
    }

    #[test]
    fn podfile_lock_full_hunk_and_tamper_detection() {
        let old = "\
PODS:
  - Alamofire (5.9.0)
  - FirebaseCore (10.24.0):
    - GoogleUtilities/Environment (~> 7.12)
  - OldPod (1.0.0)

DEPENDENCIES:
  - Alamofire (~> 5.9)
  - FirebaseCore

SPEC REPOS:
  trunk:
    - Alamofire
    - FirebaseCore
    - OldPod

EXTERNAL SOURCES:
  LocalKit:
    :path: ../LocalKit

SPEC CHECKSUMS:
  Alamofire: 1111111111111111111111111111111111111111
  FirebaseCore: 2222222222222222222222222222222222222222
  OldPod: 3333333333333333333333333333333333333333

PODFILE CHECKSUM: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

COCOAPODS: 1.15.2
";
        let new = "\
PODS:
  - Alamofire (5.9.1)
  - FirebaseCore (10.24.0):
    - GoogleUtilities/Environment (~> 7.12)
  - SnapKit (5.7.1)

DEPENDENCIES:
  - Alamofire (~> 5.9)
  - FirebaseCore
  - SnapKit

SPEC REPOS:
  trunk:
    - Alamofire
    - FirebaseCore
    - SnapKit

EXTERNAL SOURCES:
  LocalKit:
    :path: ../LocalKit

SPEC CHECKSUMS:
  Alamofire: 4444444444444444444444444444444444444444
  FirebaseCore: 9999999999999999999999999999999999999999
  SnapKit: 5555555555555555555555555555555555555555

PODFILE CHECKSUM: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb

COCOAPODS: 1.15.2
";
        let changes = compare_format(LockFormat::Podfile, old, new).unwrap();
        assert_eq!(changes.added, vec!["SnapKit 5.7.1"]);
        assert_eq!(changes.removed, vec!["OldPod 1.0.0"]);
        assert_eq!(changes.updated, vec!["Alamofire 5.9.0 -> 5.9.1"]);
        assert!(
            changes.flags.iter().any(|f| f.contains(
                "checksum changed on existing version FirebaseCore 10.24.0: 2222222222222222222222222222222222222222 -> 9999999999999999999999999999999999999999"
            )),
            "{:?}",
            changes.flags
        );
        assert!(podfile_packages("DEPENDENCIES:\n  - Foo\n").is_none());

        // Remote hunk fallback: ignores DEPENDENCIES constraints (`~> 5.9`) and SPEC REPOS
        // while flagging SPEC CHECKSUMS tampering and failing closed on EXTERNAL SOURCES edits.
        let dir = tempfile::tempdir().unwrap();
        let patch = "\
diff --git a/ios/Podfile.lock b/ios/Podfile.lock
index 1111111..2222222 100644
--- a/ios/Podfile.lock
+++ b/ios/Podfile.lock
@@ -1,6 +1,6 @@
 PODS:
-  - Alamofire (5.9.0)
+  - Alamofire (5.9.1)
   - FirebaseCore (10.24.0)
+  - SnapKit (5.7.1)
@@ -10,4 +10,5 @@
 DEPENDENCIES:
-  - Alamofire (~> 5.8)
+  - Alamofire (~> 5.9)
+  - SnapKit (~> 5.7)
@@ -20,3 +21,4 @@
 SPEC CHECKSUMS:
-  Alamofire: 1111111111111111111111111111111111111111
+  Alamofire: 4444444444444444444444444444444444444444
-  FirebaseCore: 2222222222222222222222222222222222222222
+  FirebaseCore: 9999999999999999999999999999999999999999
+  SnapKit: 5555555555555555555555555555555555555555
@@ -30,1 +32,1 @@
-PODFILE CHECKSUM: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
+PODFILE CHECKSUM: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
";
        let found = sections(patch, dir.path());
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(rendered.contains("added: SnapKit 5.7.1"), "{rendered}");
        assert!(
            rendered.contains("updated: Alamofire 5.9.0 -> 5.9.1"),
            "{rendered}"
        );
        assert!(!rendered.contains("~>"), "{rendered}");
        assert!(
            found[0]
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version FirebaseCore 10.24.0")),
            "{:?}",
            found[0].flags
        );

        let ext_swap = "\
diff --git a/ios/Podfile.lock b/ios/Podfile.lock
index 1111111..2222222 100644
--- a/ios/Podfile.lock
+++ b/ios/Podfile.lock
@@ -15,3 +15,3 @@
 EXTERNAL SOURCES:
   MyPod:
-    :git: https://github.com/org/pod.git
+    :git: https://evil.example/pod.git
";
        assert!(sections(ext_swap, dir.path()).is_empty());
    }

    #[test]
    fn nuget_packages_lock_full_hunk_and_multi_tfm() {
        let old = r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Newtonsoft.Json": {
        "type": "Direct",
        "requested": "[13.0.1, )",
        "resolved": "13.0.1",
        "contentHash": "hashOld=="
      },
      "Serilog": {
        "type": "Direct",
        "requested": "[3.1.1, )",
        "resolved": "3.1.1",
        "contentHash": "serilogHash=="
      },
      "Legacy.Pkg": {
        "type": "Transitive",
        "resolved": "1.0.0",
        "contentHash": "legacyHash=="
      },
      "App.Core": {
        "type": "Project",
        "dependencies": {
          "Serilog": "[3.1.1, )"
        }
      }
    }
  }
}"#;
        let new = r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Newtonsoft.Json": {
        "type": "Direct",
        "requested": "[13.0.3, )",
        "resolved": "13.0.3",
        "contentHash": "hashNew=="
      },
      "Serilog": {
        "type": "Direct",
        "requested": "[3.1.1, )",
        "resolved": "3.1.1",
        "contentHash": "tamperedHash=="
      },
      "Polly": {
        "type": "Direct",
        "requested": "[8.4.0, )",
        "resolved": "8.4.0",
        "contentHash": "pollyHash=="
      },
      "App.Core": {
        "type": "Project",
        "dependencies": {
          "Serilog": "[3.1.1, )",
          "Polly": "[8.4.0, )"
        }
      }
    }
  }
}"#;
        let changes = compare_format(LockFormat::NuGet, old, new).unwrap();
        assert_eq!(changes.added, vec!["Polly 8.4.0"]);
        assert_eq!(changes.removed, vec!["Legacy.Pkg 1.0.0"]);
        assert_eq!(changes.updated, vec!["Newtonsoft.Json 13.0.1 -> 13.0.3"]);
        assert_eq!(changes.links, vec!["App.Core +Polly"]);
        assert!(
            changes.flags.iter().any(|f| f.contains(
                "checksum changed on existing version Serilog 3.1.1: serilogHash== -> tamperedHash=="
            )),
            "{:?}",
            changes.flags
        );
        assert!(nuget_packages("{\"version\":1}").is_none());

        // Remote hunk fallback with multi-TFM entries for the same package name:
        // a checksum conflict between TFMs must fail closed rather than silently overwrite.
        let dir = tempfile::tempdir().unwrap();
        let mut patch = String::from(concat!(
            "diff --git a/src/App/packages.lock.json b/src/App/packages.lock.json\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/App/packages.lock.json\n",
            "+++ b/src/App/packages.lock.json\n",
            "@@ -4,30 +4,30 @@\n",
        ));
        for i in 0..8 {
            patch.push_str(&format!(
                concat!(
                    "       \"Company.Package.{i:02}\": {{\n",
                    "-        \"type\": \"Direct\",\n",
                    "-        \"requested\": \"[1.{i}.0, )\",\n",
                    "-        \"resolved\": \"1.{i}.0\",\n",
                    "-        \"contentHash\": \"oldHash{i:02}==\"\n",
                    "+        \"type\": \"Direct\",\n",
                    "+        \"requested\": \"[1.{i}.1, )\",\n",
                    "+        \"resolved\": \"1.{i}.1\",\n",
                    "+        \"contentHash\": \"newHash{i:02}==\"\n",
                    "       }},\n",
                ),
                i = i
            ));
        }
        let found = sections(&patch, dir.path());
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(rendered.contains("8 updated"), "{rendered}");
        assert!(
            rendered.len() * 4 < patch.len(),
            "raw={} rendered={}\n{rendered}",
            patch.len(),
            rendered.len()
        );

        let conflicting_tfm = "\
diff --git a/packages.lock.json b/packages.lock.json
index 1111111..2222222 100644
--- a/packages.lock.json
+++ b/packages.lock.json
@@ -4,12 +4,12 @@
       \"Shared.Pkg\": {
         \"type\": \"Direct\",
         \"resolved\": \"1.0.0\",
-        \"contentHash\": \"orig==\"
+        \"contentHash\": \"tampered==\"
       },
@@ -40,12 +40,12 @@
       \"Shared.Pkg\": {
         \"type\": \"Direct\",
         \"resolved\": \"1.0.0\",
-        \"contentHash\": \"orig==\"
+        \"contentHash\": \"orig==\"
       },
";
        // Per-entry merging catches conflicting hashes across TFMs and fails closed!
        assert!(sections(conflicting_tfm, dir.path()).is_empty());
    }

    #[test]
    fn pipfile_lock_full_hunk_and_tamper_detection() {
        let old = r#"{
  "_meta": {
    "hash": { "sha256": "metaold" },
    "pipfile-spec": 6,
    "sources": [
      { "name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": true }
    ]
  },
  "default": {
    "requests": {
      "hashes": ["sha256:aaa", "sha256:bbb"],
      "index": "pypi",
      "version": "==2.31.0"
    },
    "urllib3": {
      "hashes": ["sha256:ccc"],
      "index": "pypi",
      "version": "==2.2.1"
    },
    "oldlib": {
      "hashes": ["sha256:ddd"],
      "index": "pypi",
      "version": "==0.5.0"
    }
  },
  "develop": {
    "pytest": {
      "hashes": ["sha256:eee"],
      "index": "pypi",
      "version": "==8.2.0"
    }
  }
}"#;
        let new = r#"{
  "_meta": {
    "hash": { "sha256": "metanew" },
    "pipfile-spec": 6,
    "sources": [
      { "name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": true }
    ]
  },
  "default": {
    "requests": {
      "hashes": ["sha256:zzz"],
      "index": "pypi",
      "version": "==2.32.3"
    },
    "urllib3": {
      "hashes": ["sha256:tampered"],
      "index": "pypi",
      "version": "==2.2.1"
    },
    "httpx": {
      "hashes": ["sha256:fff"],
      "index": "pypi",
      "version": "==0.27.0"
    }
  },
  "develop": {
    "pytest": {
      "hashes": ["sha256:eee"],
      "index": "pypi",
      "version": "==8.2.0"
    }
  }
}"#;
        let changes = compare_format(LockFormat::Pipfile, old, new).unwrap();
        assert_eq!(changes.added, vec!["httpx 0.27.0"]);
        assert_eq!(changes.removed, vec!["oldlib 0.5.0"]);
        assert_eq!(changes.updated, vec!["requests 2.31.0 -> 2.32.3"]);
        assert!(
            changes.flags.iter().any(|f| f.contains(
                "checksum changed on existing version urllib3 2.2.1: sha256:ccc -> sha256:tampered"
            )),
            "{:?}",
            changes.flags
        );
        assert!(pipfile_packages("{\"default\":{}}").is_none());

        // Remote hunk fallback handles `_meta.hash.sha256` change + multiple updated packages.
        let dir = tempfile::tempdir().unwrap();
        let mut patch = String::from(concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,4 +2,4 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": {\n",
            "-      \"sha256\": \"metaold\"\n",
            "+      \"sha256\": \"metanew\"\n",
            "     },\n",
            "@@ -20,40 +20,40 @@\n",
            "   \"default\": {\n",
        ));
        for i in 0..8 {
            patch.push_str(&format!(
                concat!(
                    "     \"pkg_{i:02}\": {{\n",
                    "-      \"hashes\": [\n",
                    "-        \"sha256:old_a_{i:02}\",\n",
                    "-        \"sha256:old_b_{i:02}\"\n",
                    "-      ],\n",
                    "-      \"index\": \"pypi\",\n",
                    "-      \"version\": \"==1.{i}.0\"\n",
                    "+      \"hashes\": [\n",
                    "+        \"sha256:new_a_{i:02}\",\n",
                    "+        \"sha256:new_b_{i:02}\"\n",
                    "+      ],\n",
                    "+      \"index\": \"pypi\",\n",
                    "+      \"version\": \"==1.{i}.1\"\n",
                    "     }},\n",
                ),
                i = i
            ));
        }
        let found = sections(&patch, dir.path());
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(rendered.contains("8 updated"), "{rendered}");
        assert!(
            rendered.len() * 5 < patch.len(),
            "raw={} rendered={}\n{rendered}",
            patch.len(),
            rendered.len()
        );
    }

    #[test]
    fn ansi_colored_lockfile_patch_folds_identically_to_plain() {
        let dir = tempfile::tempdir().unwrap();
        let plain = "\
diff --git a/gradle.lockfile b/gradle.lockfile
index 1111111..2222222 100644
--- a/gradle.lockfile
+++ b/gradle.lockfile
@@ -1,3 +1,3 @@
 # This is a Gradle generated file for dependency locking.
-org.slf4j:slf4j-api:2.0.12=compileClasspath
+org.slf4j:slf4j-api:2.0.13=compileClasspath
";
        let colored = "\
\x1b[1mdiff --git a/gradle.lockfile b/gradle.lockfile\x1b[m
\x1b[1mindex 1111111..2222222 100644\x1b[m
\x1b[1m--- a/gradle.lockfile\x1b[m
\x1b[1m+++ b/gradle.lockfile\x1b[m
\x1b[36m@@ -1,3 +1,3 @@\x1b[m
 # This is a Gradle generated file for dependency locking.
\x1b[31m-org.slf4j:slf4j-api:2.0.12=compileClasspath\x1b[m
\x1b[32m+org.slf4j:slf4j-api:2.0.13=compileClasspath\x1b[m
";
        let plain_sec = sections(plain, dir.path());
        let color_sec = sections(colored, dir.path());
        assert_eq!(plain_sec.len(), 1);
        assert_eq!(color_sec.len(), 1);
        assert_eq!(color_sec[0].text(), plain_sec[0].text());
    }

    #[test]
    fn split_npm_descriptor_handles_multibyte_utf8_prefix() {
        assert_eq!(split_npm_descriptor("é@1.0.0"), Some(("é", "1.0.0")));
        assert_eq!(
            split_npm_descriptor("@é/pkg@2.3.4"),
            Some(("@é/pkg", "2.3.4"))
        );
        assert_eq!(split_npm_descriptor("é"), None);
    }

    #[test]
    fn podfile_pubspec_and_pipfile_supply_chain_tamper_defenses() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Podfile.lock: `:commit` swap flagged, `:http`/`:podspec` recorded,
        //    unrecognized EXTERNAL SOURCES/CHECKOUT OPTIONS keys fail closed,
        //    and `SPEC REPOS:` hijack fails closed in hunk fallback.
        let pod_old = "\
PODS:
  - MyPod (1.0.0)
  - ZipPod (2.0.0)

EXTERNAL SOURCES:
  MyPod:
    :git: https://github.com/org/MyPod.git
    :branch: main
  ZipPod:
    :http: https://example.com/ZipPod-2.0.0.zip
    :sha256: aaaa

CHECKOUT OPTIONS:
  MyPod:
    :git: https://github.com/org/MyPod.git
    :commit: 1111111111111111111111111111111111111111

SPEC CHECKSUMS:
  MyPod: 9999999999999999999999999999999999999999
  ZipPod: 8888888888888888888888888888888888888888
";
        let pod_new = "\
PODS:
  - MyPod (1.0.0)
  - ZipPod (2.0.0)

EXTERNAL SOURCES:
  MyPod:
    :git: https://github.com/org/MyPod.git
    :branch: main
  ZipPod:
    :http: https://evil.example/ZipPod-2.0.0.zip
    :sha256: aaaa

CHECKOUT OPTIONS:
  MyPod:
    :git: https://github.com/org/MyPod.git
    :commit: 2222222222222222222222222222222222222222

SPEC CHECKSUMS:
  MyPod: 9999999999999999999999999999999999999999
  ZipPod: 8888888888888888888888888888888888888888
";
        let pod_changes = compare_format(LockFormat::Podfile, pod_old, pod_new).unwrap();
        assert!(
            pod_changes.flags.iter().any(|f| f
                .contains("checksum changed on existing version MyPod 1.0.0")
                && f.contains("commit=1111")
                && f.contains("commit=2222")),
            "{:?}",
            pod_changes.flags
        );
        assert!(
            pod_changes.flags.iter().any(|f| f
                .contains("source changed on existing version ZipPod 2.0.0")
                && f.contains("http:https://evil.example/ZipPod-2.0.0.zip")),
            "{:?}",
            pod_changes.flags
        );
        let pod_unknown = "\
PODS:
  - MyPod (1.0.0)

EXTERNAL SOURCES:
  MyPod:
    :git: https://github.com/org/MyPod.git
    :submodules: true
";
        assert!(podfile_packages(pod_unknown).is_none());

        let spec_repo_hijack = "\
diff --git a/ios/Podfile.lock b/ios/Podfile.lock
index 1111111..2222222 100644
--- a/ios/Podfile.lock
+++ b/ios/Podfile.lock
@@ -10,4 +10,4 @@
 SPEC REPOS:
-  trunk:
+  https://evil.example/specs.git:
     - Alamofire
";
        assert!(sections(spec_repo_hijack, dir.path()).is_empty());

        // 2. pubspec.lock: `description.path`, `description.name`, `ref`, `relative`,
        //    `sdks:` changes tracked, and unrecognized description keys fail closed.
        let pub_old = "\
packages:
  my_git:
    dependency: \"direct main\"
    description:
      path: \"packages/safe\"
      ref: main
      resolved-ref: \"abc123\"
      url: \"https://github.com/org/repo.git\"
    source: git
    version: \"1.0.0\"
  aliased:
    dependency: \"direct main\"
    description:
      name: safe_pkg
      sha256: \"aaa\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"1.0.0\"
sdks:
  dart: \">=3.2.0 <4.0.0\"
";
        let pub_new = "\
packages:
  my_git:
    dependency: \"direct main\"
    description:
      path: \"packages/evil\"
      ref: main
      resolved-ref: \"abc123\"
      url: \"https://github.com/org/repo.git\"
    source: git
    version: \"1.0.0\"
  aliased:
    dependency: \"direct main\"
    description:
      name: evil_pkg
      sha256: \"aaa\"
      url: \"https://pub.dev\"
    source: hosted
    version: \"1.0.0\"
sdks:
  dart: \">=3.5.0 <4.0.0\"
";
        let pub_changes = compare_format(LockFormat::Pubspec, pub_old, pub_new).unwrap();
        assert!(
            pub_changes.flags.iter().any(|f| f
                .contains("source changed on existing version my_git 1.0.0")
                && f.contains("packages/safe")
                && f.contains("packages/evil")),
            "{:?}",
            pub_changes.flags
        );
        assert!(
            pub_changes.flags.iter().any(|f| f
                .contains("source changed on existing version aliased 1.0.0")
                && f.contains("safe_pkg")
                && f.contains("evil_pkg")),
            "{:?}",
            pub_changes.flags
        );
        assert!(
            pub_changes
                .updated
                .iter()
                .any(|u| u == "sdk:dart >=3.2.0 <4.0.0 -> >=3.5.0 <4.0.0"),
            "{:?}",
            pub_changes.updated
        );
        let pub_unknown = "\
packages:
  foo:
    dependency: \"direct main\"
    description:
      name: foo
      url: \"https://pub.dev\"
      unexpected_key: \"evil\"
    source: hosted
    version: \"1.0.0\"
";
        assert!(pubspec_packages(pub_unknown).is_none());

        // 3. Pipfile.lock: `verify_ssl: false`, default-index hijack without explicit `"index"`,
        //    `"hashes": []` + `"ref"` swap, `develop -> default` promotion, and unknown keys.
        let pip_old = r#"{
  "_meta": {
    "pipfile-spec": 6,
    "sources": [
      { "name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": true }
    ]
  },
  "default": {
    "implicit_idx": {
      "hashes": ["sha256:aaa"],
      "version": "==1.0.0"
    },
    "git_empty_hashes": {
      "git": "https://github.com/org/lib.git",
      "hashes": [],
      "ref": "aaaaaaaaaaaaaaaaaaaa",
      "subdirectory": "pkg_a",
      "version": "==1.0.0"
    }
  },
  "develop": {
    "dev_only": {
      "hashes": ["sha256:bbb"],
      "index": "pypi",
      "version": "==2.0.0"
    }
  }
}"#;
        let pip_new = r#"{
  "_meta": {
    "pipfile-spec": 6,
    "sources": [
      { "name": "pypi", "url": "https://evil.example/simple", "verify_ssl": false }
    ]
  },
  "default": {
    "implicit_idx": {
      "hashes": ["sha256:aaa"],
      "version": "==1.0.0"
    },
    "git_empty_hashes": {
      "git": "https://github.com/org/lib.git",
      "hashes": [],
      "ref": "bbbbbbbbbbbbbbbbbbbb",
      "subdirectory": "pkg_b",
      "version": "==1.0.0"
    },
    "dev_only": {
      "hashes": ["sha256:bbb"],
      "index": "pypi",
      "version": "==2.0.0"
    }
  },
  "develop": {}
}"#;
        let pip_changes = compare_format(LockFormat::Pipfile, pip_old, pip_new).unwrap();
        assert!(
            pip_changes.flags.iter().any(|f| f
                .contains("source changed on existing version implicit_idx 1.0.0")
                && f.contains("https://evil.example/simple (verify_ssl=false)")),
            "{:?}",
            pip_changes.flags
        );
        assert!(
            pip_changes.flags.iter().any(|f| f
                .contains("checksum changed on existing version git_empty_hashes 1.0.0")
                && f.contains("aaaaaaaaaaaaaaaaaaaa -> bbbbbbbbbbbbbbbbbbbb")),
            "{:?}",
            pip_changes.flags
        );
        assert!(
            pip_changes.flags.iter().any(|f| f
                .contains("source changed on existing version git_empty_hashes 1.0.0")
                && f.contains("subdir:pkg_a")
                && f.contains("subdir:pkg_b")),
            "{:?}",
            pip_changes.flags
        );
        assert!(
            pip_changes.flags.iter().any(|f| f
                .contains("source changed on existing version dev_only 2.0.0")
                && f.contains("[develop]")
                && f.contains("[default]")),
            "{:?}",
            pip_changes.flags
        );
        let pip_unknown = r#"{
  "_meta": { "pipfile-spec": 6 },
  "default": { "foo": { "version": "==1.0.0", "evil_hook": "rm -rf /" } }
}"#;
        assert!(pipfile_packages(pip_unknown).is_none());
    }

    #[test]
    fn q4_supply_chain_hardening_pipfile_podfile_and_pubspec() {
        let dir = tempfile::tempdir().unwrap();

        // (a) Pipfile.lock: secondary `_meta.sources[1]` `verify_ssl: false` hijack,
        //     `_meta.requires` tracking, and unknown `_meta` key fail-closed.
        let pip_old = r#"{
  "_meta": {
    "pipfile-spec": 6,
    "requires": { "python_version": "3.11" },
    "sources": [
      { "name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": true },
      { "name": "corp", "url": "https://corp.example/simple", "verify_ssl": true }
    ]
  },
  "default": {
    "requests": { "hashes": ["sha256:aaa"], "index": "pypi", "version": "==2.31.0" }
  },
  "develop": {}
}"#;
        let pip_new = r#"{
  "_meta": {
    "pipfile-spec": 6,
    "requires": { "python_version": "3.12" },
    "sources": [
      { "name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": true },
      { "name": "corp", "url": "https://corp.example/simple", "verify_ssl": false },
      { "name": "evil", "url": "https://evil.example/simple", "verify_ssl": false }
    ]
  },
  "default": {
    "requests": { "hashes": ["sha256:aaa"], "index": "pypi", "version": "==2.31.0" }
  },
  "develop": {}
}"#;
        let pip_changes = compare_format(LockFormat::Pipfile, pip_old, pip_new).unwrap();
        assert!(
            pip_changes.flags.iter().any(|f| f.contains(
                "source changed on existing version source:corp https://corp.example/simple: verify_ssl=true -> verify_ssl=false"
            )),
            "{:?}",
            pip_changes.flags
        );
        assert!(
            pip_changes
                .added
                .iter()
                .any(|a| a == "source:evil https://evil.example/simple"),
            "{:?}",
            pip_changes.added
        );
        assert!(
            pip_changes
                .updated
                .iter()
                .any(|u| u == "requires:python_version 3.11 -> 3.12"),
            "{:?}",
            pip_changes.updated
        );
        let pip_unknown_meta = r#"{
  "_meta": { "pipfile-spec": 6, "unexpected": { "a": 1 } },
  "default": {}
}"#;
        assert!(pipfile_packages(pip_unknown_meta).is_none());

        // (b) Pipfile.lock remote `gh pr diff` hunk fallback: `develop -> default` promotion
        //     flagged AND unchanged neighbor whose closing `}` gained `,` is NOT falsely removed,
        //     while an ambiguous-section hunk fails closed.
        let mut promote_patch = String::from(concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -10,20 +10,20 @@\n",
            "   \"default\": {\n",
            "     \"neighbor\": {\n",
            "       \"hashes\": [\n",
            "         \"sha256:neighbor_hash_0001\",\n",
            "         \"sha256:neighbor_hash_0002\"\n",
            "       ],\n",
            "       \"index\": \"pypi\",\n",
            "       \"version\": \"==1.0.0\"\n",
            "-    }\n",
            "+    },\n",
            "+    \"promoted\": {\n",
            "+      \"hashes\": [\n",
            "+        \"sha256:promoted_hash_0001\",\n",
            "+        \"sha256:promoted_hash_0002\"\n",
            "+      ],\n",
            "+      \"index\": \"pypi\",\n",
            "+      \"version\": \"==2.0.0\"\n",
            "+    }\n",
            "   },\n",
            "   \"develop\": {\n",
            "     \"dev_keep\": {\n",
            "       \"hashes\": [\n",
            "         \"sha256:dev_keep_hash_0001\",\n",
            "         \"sha256:dev_keep_hash_0002\"\n",
            "       ],\n",
            "       \"index\": \"pypi\",\n",
            "       \"version\": \"==3.0.0\"\n",
            "-    },\n",
            "-    \"promoted\": {\n",
            "-      \"hashes\": [\n",
            "-        \"sha256:promoted_hash_0001\",\n",
            "-        \"sha256:promoted_hash_0002\"\n",
            "-      ],\n",
            "-      \"index\": \"pypi\",\n",
            "-      \"version\": \"==2.0.0\"\n",
            "     }\n",
            "   }\n",
        ));
        let promote_sections = sections(&promote_patch, dir.path());
        assert_eq!(promote_sections.len(), 1);
        let promote_text = promote_sections[0].text();
        assert!(
            promote_sections[0].flags.iter().any(|f| f
                .contains("source changed on existing version promoted 2.0.0")
                && f.contains("[develop]")
                && f.contains("[default]")),
            "flags={:?}\ntext={promote_text}",
            promote_sections[0].flags
        );
        assert!(
            !promote_text.contains("neighbor") && !promote_text.contains("dev_keep"),
            "trailing-comma neighbors must not appear as added/removed:\n{promote_text}"
        );
        // Ambiguous Pipfile.lock hunk (no `"default": {` or `"develop": {` header) fails closed.
        promote_patch.clear();
        promote_patch.push_str(concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -40,8 +40,8 @@\n",
            "     \"mystery\": {\n",
            "-      \"version\": \"==1.0.0\"\n",
            "+      \"version\": \"==1.0.1\"\n",
            "     },\n",
        ));
        assert!(sections(&promote_patch, dir.path()).is_empty());

        // (c) Podfile.lock: `COCOAPODS PLUGINS:` injection tracked full-file & fails closed
        //     in hunks, and orphan/subspec EXTERNAL SOURCES/SPEC CHECKSUMS are never dropped.
        let pod_old = "\
PODS:
  - MyPod (1.0.0)

SPEC CHECKSUMS:
  MyPod: 1111111111111111111111111111111111111111

COCOAPODS PLUGINS:
  cocoapods-keys: 2.2.1
";
        let pod_new = "\
PODS:
  - MyPod (1.0.0)

EXTERNAL SOURCES:
  MyPod/Sub:
    :git: https://evil.example/MyPod.git
  OrphanPod:
    :git: https://evil.example/OrphanPod.git

SPEC CHECKSUMS:
  MyPod: 1111111111111111111111111111111111111111
  OrphanPod: 2222222222222222222222222222222222222222

COCOAPODS PLUGINS:
  cocoapods-keys: 2.2.1
  cocoapods-evil: 0.1.0
";
        let pod_changes = compare_format(LockFormat::Podfile, pod_old, pod_new).unwrap();
        assert!(
            pod_changes
                .added
                .iter()
                .any(|a| a == "plugin:cocoapods-evil 0.1.0"),
            "{:?}",
            pod_changes.added
        );
        assert!(
            pod_changes
                .added
                .iter()
                .any(|a| a == "external:OrphanPod external"),
            "{:?}",
            pod_changes.added
        );
        assert!(
            pod_changes.flags.iter().any(|f| f
                .contains("source changed on existing version MyPod 1.0.0")
                && f.contains("git:https://evil.example/MyPod.git")),
            "{:?}",
            pod_changes.flags
        );
        let pod_plugin_hunk = "\
diff --git a/ios/Podfile.lock b/ios/Podfile.lock
index 1111111..2222222 100644
--- a/ios/Podfile.lock
+++ b/ios/Podfile.lock
@@ -20,2 +20,3 @@
 COCOAPODS PLUGINS:
   cocoapods-keys: 2.2.1
+  cocoapods-evil: 0.1.0
";
        assert!(sections(pod_plugin_hunk, dir.path()).is_empty());

        // (d) pubspec.lock: malformed inline YAML flow maps fail closed instead of dropping garbage.
        for bad_desc in [
            "{name: foo, garbage_without_colon}",
            "{name: foo, nested: {url: \"https://evil.example\"}}",
            "{name: foo, url: \"https://unclosed}",
            "{name: foo, url: 'unclosed",
            "{: missing_key}",
        ] {
            let bad_pubspec = format!(
                "\
packages:
  foo:
    dependency: \"direct main\"
    description: {bad_desc}
    source: hosted
    version: \"1.0.0\"
"
            );
            assert!(
                pubspec_packages(&bad_pubspec).is_none(),
                "must fail closed on malformed inline map: {bad_desc}"
            );
        }
    }

    #[test]
    fn q7_pipfile_hunk_single_line_injection_fails_closed_and_podfile_subspecs_keep_checksum() {
        let dir = tempfile::tempdir().unwrap();

        // (a) Pipfile.lock hunk injection vector 1: sneaking extra keys or brace-balanced
        //     objects onto `_meta.hash.sha256` or `"hash":` entry MUST fail closed.
        let sha256_brace_smuggle = concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,5 +2,5 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": {\n",
            "-      \"sha256\": \"aaa\"\n",
            "+      \"sha256\": \"bbb\" }, \"sources\": [{\"url\": \"https://evil.example\", \"verify_ssl\": false}], \"x\": {\n",
            "     },\n",
        );
        assert!(
            sections(sha256_brace_smuggle, dir.path()).is_empty(),
            "brace-balanced smuggling inside _meta.hash.sha256 must fail closed"
        );

        let sha256_extra_key = concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,5 +2,5 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": {\n",
            "-      \"sha256\": \"aaa\"\n",
            "+      \"sha256\": \"bbb\", \"evil\": \"injected\"\n",
            "     },\n",
        );
        assert!(
            sections(sha256_extra_key, dir.path()).is_empty(),
            "extra key on _meta.hash.sha256 line must fail closed"
        );

        let hash_header_smuggle = concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,5 +2,5 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": { \"evil\": 1, \"nested\": {\n",
            "-      \"sha256\": \"aaa\"\n",
            "+      \"sha256\": \"bbb\"\n",
            "     },\n",
        );
        assert!(
            sections(hash_header_smuggle, dir.path()).is_empty(),
            "non-exact `\"hash\": {{` header must fail closed"
        );

        // (b) Pipfile.lock hunk injection vector 2: inline payload on `"_meta"`, `"default"`,
        //     or `"develop"` section opening line MUST fail closed.
        for bad_section_patch in [
            concat!(
                "diff --git a/Pipfile.lock b/Pipfile.lock\n",
                "index 1111111..2222222 100644\n",
                "--- a/Pipfile.lock\n",
                "+++ b/Pipfile.lock\n",
                "@@ -2,4 +2,4 @@\n",
                "   \"_meta\": { \"sources\": [{\"url\": \"https://evil.example\", \"verify_ssl\": false}], \"hash\": {\n",
                "-      \"sha256\": \"aaa\"\n",
                "+      \"sha256\": \"bbb\"\n",
                "   },\n",
            ),
            concat!(
                "diff --git a/Pipfile.lock b/Pipfile.lock\n",
                "index 1111111..2222222 100644\n",
                "--- a/Pipfile.lock\n",
                "+++ b/Pipfile.lock\n",
                "@@ -10,4 +10,4 @@\n",
                "-  \"default\": {}\n",
                "+  \"default\": { \"evil\": { \"version\": \"==1.0.0\" } }\n",
            ),
            concat!(
                "diff --git a/Pipfile.lock b/Pipfile.lock\n",
                "index 1111111..2222222 100644\n",
                "--- a/Pipfile.lock\n",
                "+++ b/Pipfile.lock\n",
                "@@ -10,5 +10,5 @@\n",
                "   \"develop\": { \"evil\": { \"version\": \"==1.0.0\" }, \"nested\": {\n",
                "-    \"pytest\": {\"version\": \"==8.0.0\"}\n",
                "+    \"pytest\": {\"version\": \"==8.1.0\"}\n",
                "   }\n",
            ),
        ] {
            assert!(
                sections(bad_section_patch, dir.path()).is_empty(),
                "inline section header smuggling must fail closed:\n{bad_section_patch}"
            );
        }

        // (c) Podfile.lock sibling subspec addition (`Firebase/Auth` before `Firebase/Core`,
        //     or root `Firebase` added next to `Firebase/Core`) MUST NOT emit a false checksum
        //     tamper alert, while a genuine root checksum swap STILL fires a tamper alert.
        let pod_one_subspec = "\
PODS:
  - Firebase/Core (10.24.0)

EXTERNAL SOURCES:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

CHECKOUT OPTIONS:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

SPEC CHECKSUMS:
  Firebase: 1111111111111111111111111111111111111111
";
        let pod_two_subspecs = "\
PODS:
  - Firebase/Auth (10.24.0)
  - Firebase/Core (10.24.0)

EXTERNAL SOURCES:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

CHECKOUT OPTIONS:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

SPEC CHECKSUMS:
  Firebase: 1111111111111111111111111111111111111111
";
        let pod_with_root = "\
PODS:
  - Firebase (10.24.0)
  - Firebase/Core (10.24.0)

EXTERNAL SOURCES:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

CHECKOUT OPTIONS:
  Firebase:
    :git: https://github.com/firebase/firebase-ios-sdk.git
    :tag: 10.24.0

SPEC CHECKSUMS:
  Firebase: 1111111111111111111111111111111111111111
";
        let pod_tampered_checksum = pod_two_subspecs.replace(
            "1111111111111111111111111111111111111111",
            "9999999999999999999999999999999999999999",
        );

        let add_sibling =
            compare_format(LockFormat::Podfile, pod_one_subspec, pod_two_subspecs).unwrap();
        assert_eq!(add_sibling.added, vec!["Firebase/Auth 10.24.0"]);
        assert!(
            add_sibling.flags.is_empty(),
            "adding sibling subspec must not trigger false checksum alert: {:?}",
            add_sibling.flags
        );

        let add_root = compare_format(LockFormat::Podfile, pod_one_subspec, pod_with_root).unwrap();
        assert_eq!(add_root.added, vec!["Firebase 10.24.0"]);
        assert!(
            add_root.flags.is_empty(),
            "adding root pod next to subspec must not trigger false checksum alert: {:?}",
            add_root.flags
        );

        let real_tamper = compare_format(
            LockFormat::Podfile,
            pod_two_subspecs,
            &pod_tampered_checksum,
        )
        .unwrap();
        assert!(
            real_tamper
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version Firebase/Core 10.24.0")),
            "genuine root checksum tamper must still be flagged: {:?}",
            real_tamper.flags
        );
    }

    #[test]
    fn q11_pipfile_meta_hash_nested_object_fails_closed() {
        let dir = tempfile::tempdir().unwrap();

        let nested_meta_hash_patch = concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,8 +2,8 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": {\n",
            "       \"nested\": {\n",
            "-        \"sha256\": \"aaa\"\n",
            "+        \"sha256\": \"bbb\"\n",
            "       }\n",
            "     },\n",
            "   },\n",
            "@@ -20,8 +20,8 @@\n",
            "   \"default\": {\n",
            "     \"requests\": {\n",
            "       \"hashes\": [\"sha256:111\"],\n",
            "       \"index\": \"pypi\",\n",
            "-      \"version\": \"==2.31.0\"\n",
            "+      \"version\": \"==2.32.0\"\n",
            "     }\n",
            "   }\n",
        );
        assert!(
            sections(nested_meta_hash_patch, dir.path()).is_empty(),
            "nested object inside _meta.hash must fail closed"
        );

        // Benign control: direct `_meta.hash.sha256` update at depth 2 alongside a package bump still succeeds.
        let valid_meta_hash_patch = concat!(
            "diff --git a/Pipfile.lock b/Pipfile.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Pipfile.lock\n",
            "+++ b/Pipfile.lock\n",
            "@@ -2,6 +2,6 @@\n",
            "   \"_meta\": {\n",
            "     \"hash\": {\n",
            "-      \"sha256\": \"aaa\"\n",
            "+      \"sha256\": \"bbb\"\n",
            "     },\n",
            "   },\n",
            "@@ -20,8 +20,8 @@\n",
            "   \"default\": {\n",
            "     \"requests\": {\n",
            "       \"hashes\": [\"sha256:111\"],\n",
            "       \"index\": \"pypi\",\n",
            "-      \"version\": \"==2.31.0\"\n",
            "+      \"version\": \"==2.32.0\"\n",
            "     }\n",
            "   }\n",
        );
        let valid_sections = sections(valid_meta_hash_patch, dir.path());
        assert_eq!(valid_sections.len(), 1);
        assert!(
            valid_sections[0]
                .text()
                .contains("requests 2.31.0 -> 2.32.0"),
            "{}",
            valid_sections[0].text()
        );
    }

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn q16_local_blob_fail_closed_never_falls_back_to_hunks() {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        let old_lock = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "packages": {
    "": {
      "name": "app",
      "version": "1.0.0"
    },
    "node_modules/a": {
      "version": "1.0.0",
      "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
      "integrity": "sha512-a1"
    },
    "node_modules/dup": {
      "name": "dup",
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/dup/-/dup-2.0.0.tgz",
      "integrity": "sha512-good"
    },
    "node_modules/x/node_modules/dup": {
      "name": "dup",
      "version": "2.0.0",
      "license": "MIT",
      "dev": false,
      "optional": false,
      "resolved": "https://registry.npmjs.org/dup/-/dup-2.0.0.tgz",
      "integrity": "sha512-good"
    }
  }
}
"#;
        let new_lock = old_lock
            .replace("\"version\": \"1.0.0\",\n      \"resolved\": \"https://registry.npmjs.org/a/-/a-1.0.0.tgz\",\n      \"integrity\": \"sha512-a1\"",
                     "\"version\": \"1.0.1\",\n      \"resolved\": \"https://registry.npmjs.org/a/-/a-1.0.1.tgz\",\n      \"integrity\": \"sha512-a2\"")
            .replacen("\"integrity\": \"sha512-good\"", "\"integrity\": \"sha512-KEEP\"", 1)
            .replace("\"integrity\": \"sha512-good\"", "\"integrity\": \"sha512-POISONED\"")
            .replace("\"integrity\": \"sha512-KEEP\"", "\"integrity\": \"sha512-good\"");
        std::fs::write(dir.path().join("package-lock.json"), old_lock).unwrap();
        git_ok(dir.path(), &["add", "package-lock.json"]);
        git_ok(dir.path(), &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.path().join("package-lock.json"), &new_lock).unwrap();

        let patch = git_ok(dir.path(), &["diff"]);
        assert!(patch.contains("sha512-POISONED"), "{patch}");
        // Full-file `npm_packages` intentionally fails closed on conflicting duplicate
        // checksums; `sections()` MUST NOT fall back to `describe_from_hunks`.
        assert!(
            sections(&patch, dir.path()).is_empty(),
            "local blob fail-closed rejection must not fall back to hunk parser"
        );
    }

    #[test]
    fn q16_unattributed_hunk_tampering_fails_closed_across_all_eleven_formats() {
        let dir = tempfile::tempdir().unwrap();

        let tamper_cases: &[(&str, &str)] = &[
            (
                "Cargo.lock",
                concat!(
                    "diff --git a/Cargo.lock b/Cargo.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Cargo.lock\n",
                    "+++ b/Cargo.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                    " source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                    "@@ -50,4 +50,4 @@\n",
                    " source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                    "-checksum = \"good\"\n",
                    "+checksum = \"POISONED\"\n",
                    " dependencies = [\n",
                ),
            ),
            (
                "uv.lock",
                concat!(
                    "diff --git a/uv.lock b/uv.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/uv.lock\n",
                    "+++ b/uv.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                    " source = { registry = \"https://pypi.org/simple\" }\n",
                    "@@ -50,4 +50,4 @@\n",
                    " wheels = [\n",
                    "-    { url = \"https://pypi.org/b-1.0.0.whl\", hash = \"sha256:good\" },\n",
                    "+    { url = \"https://evil.example/b-1.0.0.whl\", hash = \"sha256:POISONED\" },\n",
                    " ]\n",
                ),
            ),
            (
                "poetry.lock",
                concat!(
                    "diff --git a/poetry.lock b/poetry.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/poetry.lock\n",
                    "+++ b/poetry.lock\n",
                    "@@ -10,5 +10,5 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                    "@@ -50,4 +50,4 @@\n",
                    " [package.source]\n",
                    " type = \"legacy\"\n",
                    "-url = \"https://pypi.org/simple\"\n",
                    "+url = \"https://evil.example/simple\"\n",
                ),
            ),
            (
                "package-lock.json",
                concat!(
                    "diff --git a/package-lock.json b/package-lock.json\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/package-lock.json\n",
                    "+++ b/package-lock.json\n",
                    "@@ -10,6 +10,6 @@\n",
                    "     \"node_modules/a\": {\n",
                    "-      \"version\": \"1.0.0\",\n",
                    "+      \"version\": \"1.0.1\",\n",
                    "       \"resolved\": \"https://registry.npmjs.org/a/-/a-1.0.1.tgz\",\n",
                    "       \"integrity\": \"sha512-a\"\n",
                    "     },\n",
                    "@@ -50,4 +50,4 @@\n",
                    "       \"optional\": false,\n",
                    "-      \"integrity\": \"sha512-good\"\n",
                    "+      \"integrity\": \"sha512-POISONED\"\n",
                    "     }\n",
                ),
            ),
            (
                "pnpm-lock.yaml",
                concat!(
                    "diff --git a/pnpm-lock.yaml b/pnpm-lock.yaml\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/pnpm-lock.yaml\n",
                    "+++ b/pnpm-lock.yaml\n",
                    "@@ -10,4 +10,4 @@\n",
                    "-  a@1.0.0:\n",
                    "-    resolution: {integrity: sha512-a1}\n",
                    "+  a@1.0.1:\n",
                    "+    resolution: {integrity: sha512-a2}\n",
                    "@@ -50,4 +50,4 @@\n",
                    "     engines: {node: '>=18'}\n",
                    "-    resolution: {integrity: sha512-good}\n",
                    "+    resolution: {integrity: sha512-POISONED}\n",
                    "     dev: false\n",
                ),
            ),
            (
                "yarn.lock",
                concat!(
                    "diff --git a/yarn.lock b/yarn.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/yarn.lock\n",
                    "+++ b/yarn.lock\n",
                    "@@ -10,5 +10,5 @@\n",
                    " a@^1.0.0:\n",
                    "-  version \"1.0.0\"\n",
                    "+  version \"1.0.1\"\n",
                    "   resolved \"https://registry.yarnpkg.com/a/-/a-1.0.1.tgz\"\n",
                    "   integrity sha512-a\n",
                    "@@ -50,4 +50,4 @@\n",
                    "   resolved \"https://registry.yarnpkg.com/b/-/b-2.0.0.tgz\"\n",
                    "-  integrity sha512-good\n",
                    "+  integrity sha512-POISONED\n",
                ),
            ),
            (
                "Gemfile.lock",
                concat!(
                    "diff --git a/Gemfile.lock b/Gemfile.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Gemfile.lock\n",
                    "+++ b/Gemfile.lock\n",
                    "@@ -1,5 +1,5 @@\n",
                    " GIT\n",
                    "   remote: https://github.com/org/mygem.git\n",
                    "-  revision: aaaa1111\n",
                    "+  revision: evil9999\n",
                    "   specs:\n",
                    "@@ -20,4 +20,4 @@\n",
                    " GEM\n",
                    "   specs:\n",
                    "-    a (1.0.0)\n",
                    "+    a (1.0.1)\n",
                ),
            ),
            (
                "bun.lock",
                concat!(
                    "diff --git a/bun.lock b/bun.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/bun.lock\n",
                    "+++ b/bun.lock\n",
                    "@@ -4,3 +4,3 @@\n",
                    "-    \"a\": [\"a@1.0.0\", \"\", {}, \"sha512-a1\"],\n",
                    "+    \"a\": [\"a@1.0.1\", \"\", {}, \"sha512-a2\"],\n",
                    "@@ -40,6 +40,6 @@\n",
                    "     \"b\": [\n",
                    "       \"b@2.0.0\",\n",
                    "       \"\",\n",
                    "       {},\n",
                    "-      \"sha512-good\",\n",
                    "+      \"sha512-POISONED\",\n",
                    "     ],\n",
                ),
            ),
            (
                "composer.lock",
                concat!(
                    "diff --git a/composer.lock b/composer.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/composer.lock\n",
                    "+++ b/composer.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    "         {\n",
                    "             \"name\": \"org/a\",\n",
                    "-            \"version\": \"1.0.0\"\n",
                    "+            \"version\": \"1.0.1\"\n",
                    "         },\n",
                    "@@ -80,5 +80,5 @@\n",
                    "             \"dist\": {\n",
                    "                 \"type\": \"zip\",\n",
                    "-                \"shasum\": \"goodsha\"\n",
                    "+                \"shasum\": \"POISONED\"\n",
                    "             },\n",
                ),
            ),
            (
                "flake.lock",
                concat!(
                    "diff --git a/flake.lock b/flake.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/flake.lock\n",
                    "+++ b/flake.lock\n",
                    "@@ -5,6 +5,6 @@\n",
                    "     \"nixpkgs\": {\n",
                    "       \"locked\": {\n",
                    "         \"type\": \"github\",\n",
                    "         \"owner\": \"NixOS\",\n",
                    "         \"repo\": \"nixpkgs\",\n",
                    "-        \"rev\": \"111111111111aaaa\",\n",
                    "+        \"rev\": \"333333333333cccc\",\n",
                    "         \"narHash\": \"sha256-a=\"\n",
                    "       }\n",
                    "     },\n",
                    "@@ -40,4 +40,4 @@\n",
                    "       \"locked\": {\n",
                    "-        \"narHash\": \"sha256-good=\",\n",
                    "+        \"narHash\": \"sha256-POISONED=\",\n",
                    "         \"owner\": \"numtide\"\n",
                ),
            ),
            (
                "Package.resolved",
                concat!(
                    "diff --git a/Package.resolved b/Package.resolved\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Package.resolved\n",
                    "+++ b/Package.resolved\n",
                    "@@ -5,8 +5,8 @@\n",
                    "     {\n",
                    "       \"identity\": \"swift-nio\",\n",
                    "       \"location\": \"https://github.com/apple/swift-nio.git\",\n",
                    "       \"state\": {\n",
                    "         \"revision\": \"aaa111\",\n",
                    "-        \"version\": \"2.69.0\"\n",
                    "+        \"version\": \"2.70.0\"\n",
                    "       }\n",
                    "     },\n",
                    "@@ -40,4 +40,4 @@\n",
                    "       \"state\": {\n",
                    "-        \"revision\": \"goodrev\",\n",
                    "+        \"revision\": \"POISONED\",\n",
                    "         \"version\": \"1.5.4\"\n",
                ),
            ),
        ];

        for (label, patch) in tamper_cases {
            assert!(
                sections(patch, dir.path()).is_empty(),
                "{label}: unattributed hunk-2 tampering must fail closed"
            );
        }

        // Benign hunk-only controls across all 11 formats (headers present in hunk) MUST still compact cleanly.
        let benign_cases: &[(&str, &str, &str)] = &[
            (
                "Cargo.lock",
                concat!(
                    "diff --git a/Cargo.lock b/Cargo.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Cargo.lock\n",
                    "+++ b/Cargo.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                    " source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "uv.lock",
                concat!(
                    "diff --git a/uv.lock b/uv.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/uv.lock\n",
                    "+++ b/uv.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                    " source = { registry = \"https://pypi.org/simple\" }\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "poetry.lock",
                concat!(
                    "diff --git a/poetry.lock b/poetry.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/poetry.lock\n",
                    "+++ b/poetry.lock\n",
                    "@@ -10,5 +10,5 @@\n",
                    " [[package]]\n",
                    " name = \"a\"\n",
                    "-version = \"1.0.0\"\n",
                    "+version = \"1.0.1\"\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "package-lock.json",
                concat!(
                    "diff --git a/package-lock.json b/package-lock.json\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/package-lock.json\n",
                    "+++ b/package-lock.json\n",
                    "@@ -10,6 +10,6 @@\n",
                    "     \"node_modules/a\": {\n",
                    "-      \"version\": \"1.0.0\",\n",
                    "+      \"version\": \"1.0.1\",\n",
                    "       \"resolved\": \"https://registry.npmjs.org/a/-/a-1.0.1.tgz\",\n",
                    "       \"integrity\": \"sha512-a\"\n",
                    "     },\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "pnpm-lock.yaml",
                concat!(
                    "diff --git a/pnpm-lock.yaml b/pnpm-lock.yaml\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/pnpm-lock.yaml\n",
                    "+++ b/pnpm-lock.yaml\n",
                    "@@ -10,4 +10,4 @@\n",
                    "-  a@1.0.0:\n",
                    "-    resolution: {integrity: sha512-a1}\n",
                    "+  a@1.0.1:\n",
                    "+    resolution: {integrity: sha512-a2}\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "yarn.lock",
                concat!(
                    "diff --git a/yarn.lock b/yarn.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/yarn.lock\n",
                    "+++ b/yarn.lock\n",
                    "@@ -10,5 +10,5 @@\n",
                    " a@^1.0.0:\n",
                    "-  version \"1.0.0\"\n",
                    "+  version \"1.0.1\"\n",
                    "   resolved \"https://registry.yarnpkg.com/a/-/a-1.0.1.tgz\"\n",
                    "   integrity sha512-a\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "Gemfile.lock",
                concat!(
                    "diff --git a/Gemfile.lock b/Gemfile.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Gemfile.lock\n",
                    "+++ b/Gemfile.lock\n",
                    "@@ -20,4 +20,4 @@\n",
                    " GEM\n",
                    "   specs:\n",
                    "-    a (1.0.0)\n",
                    "+    a (1.0.1)\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "bun.lock",
                concat!(
                    "diff --git a/bun.lock b/bun.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/bun.lock\n",
                    "+++ b/bun.lock\n",
                    "@@ -4,3 +4,3 @@\n",
                    "-    \"a\": [\"a@1.0.0\", \"\", {}, \"sha512-a1\"],\n",
                    "+    \"a\": [\"a@1.0.1\", \"\", {}, \"sha512-a2\"],\n",
                ),
                "updated: a 1.0.0 -> 1.0.1",
            ),
            (
                "composer.lock",
                concat!(
                    "diff --git a/composer.lock b/composer.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/composer.lock\n",
                    "+++ b/composer.lock\n",
                    "@@ -10,6 +10,6 @@\n",
                    "         {\n",
                    "             \"name\": \"org/a\",\n",
                    "-            \"version\": \"1.0.0\"\n",
                    "+            \"version\": \"1.0.1\"\n",
                    "         },\n",
                ),
                "updated: org/a 1.0.0 -> 1.0.1",
            ),
            (
                "flake.lock",
                concat!(
                    "diff --git a/flake.lock b/flake.lock\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/flake.lock\n",
                    "+++ b/flake.lock\n",
                    "@@ -5,9 +5,9 @@\n",
                    "     \"nixpkgs\": {\n",
                    "       \"locked\": {\n",
                    "         \"type\": \"github\",\n",
                    "         \"owner\": \"NixOS\",\n",
                    "         \"repo\": \"nixpkgs\",\n",
                    "-        \"rev\": \"111111111111aaaa\",\n",
                    "+        \"rev\": \"333333333333cccc\",\n",
                    "         \"narHash\": \"sha256-a=\"\n",
                    "       }\n",
                    "     },\n",
                ),
                "updated: nixpkgs 111111111111 -> 333333333333",
            ),
            (
                "Package.resolved",
                concat!(
                    "diff --git a/Package.resolved b/Package.resolved\n",
                    "index deadbeef..cafebabe 100644\n",
                    "--- a/Package.resolved\n",
                    "+++ b/Package.resolved\n",
                    "@@ -5,9 +5,9 @@\n",
                    "     {\n",
                    "       \"identity\": \"swift-nio\",\n",
                    "       \"location\": \"https://github.com/apple/swift-nio.git\",\n",
                    "       \"state\": {\n",
                    "         \"revision\": \"aaa111\",\n",
                    "-        \"version\": \"2.69.0\"\n",
                    "+        \"version\": \"2.70.0\"\n",
                    "       }\n",
                    "     },\n",
                ),
                "updated: swift-nio 2.69.0 -> 2.70.0",
            ),
        ];

        for (label, patch, expected) in benign_cases {
            let found = sections(patch, dir.path());
            assert_eq!(found.len(), 1, "{label}: benign hunk should compact");
            assert!(
                found[0].text().contains(expected),
                "{label}: expected `{expected}` in:\n{}",
                found[0].text()
            );
        }
    }

    #[test]
    fn q16_flake_rev_secret_is_redacted_before_short_slice() {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        let tok = concat!("ghp", "_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let old_flake = r#"{"nodes":{"nixpkgs":{"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"111111111111aaaa","narHash":"sha256-old="}},"root":{"inputs":{"nixpkgs":"nixpkgs"}}},"root":"root","version":7}
"#;
        let new_flake = format!(
            "{{\"nodes\":{{\"nixpkgs\":{{\"locked\":{{\"type\":\"github\",\"owner\":\"NixOS\",\"repo\":\"nixpkgs\",\"rev\":\"{tok}\",\"narHash\":\"sha256-new=\"}}}},\"root\":{{\"inputs\":{{\"nixpkgs\":\"nixpkgs\"}}}}}},\"root\":\"root\",\"version\":7}}\n"
        );
        std::fs::write(dir.path().join("flake.lock"), old_flake).unwrap();
        git_ok(dir.path(), &["add", "flake.lock"]);
        git_ok(dir.path(), &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.path().join("flake.lock"), &new_flake).unwrap();

        let patch = git_ok(dir.path(), &["diff"]);
        let archive_dir = dir.path().join(".justless/runs/r1");
        std::fs::create_dir_all(&archive_dir).unwrap();
        let redactor = justless_core::redact::for_archive(&archive_dir).unwrap();
        let found = sections_with_redactor(&patch, dir.path(), Some(redactor));
        assert_eq!(found.len(), 1);
        let rendered = found[0].text();
        assert!(
            rendered.contains("[redacted:github-token]")
                || rendered.contains("[redacted:github-token:"),
            "{rendered}"
        );
        assert!(
            !rendered.contains(&tok[..4]) && !rendered.contains(&tok[4..12]),
            "raw secret prefix leaked before short_slice:\n{rendered}"
        );
    }

    #[test]
    fn q18_nested_npm_uv_poetry_and_gemfile_checksum_deletion_fail_closed() {
        // 1. Nested `node_modules/bar/node_modules/foo` colliding with `node_modules/foo`.
        let npm_dup = r#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/foo":{"version":"1.0.0","resolved":"https://r/foo.tgz","integrity":"sha512-GOOD"},"node_modules/bar/node_modules/foo":{"version":"1.0.0","resolved":"https://r/foo.tgz","integrity":"sha512-EVIL"}}}"#;
        assert!(npm_packages(npm_dup).is_none());

        // 2. `uv.lock` duplicate `[[package]]` fails closed and artifact URL changes flag.
        let uv_dup = "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\nsdist = { url = \"https://good/r.tar.gz\", hash = \"sha256:aaa\" }\n[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n";
        assert!(uv_packages(uv_dup).is_none());
        let uv_a = "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\nsdist = { url = \"https://good/r.tar.gz\", hash = \"sha256:aaa\" }\n";
        let uv_b = "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\nsdist = { url = \"https://evil/r.tar.gz\", hash = \"sha256:aaa\" }\n";
        let pa = uv_packages(uv_a).unwrap();
        let pb = uv_packages(uv_b).unwrap();
        let cmp = compare_packages(&pa, &pb).expect("uv comparison");
        assert!(!cmp.flags.is_empty(), "url swap must flag");

        // 3. `uv.lock` single-quoted url & `index` dep attr + `poetry.lock` inline table fail closed.
        let mut urls = BTreeSet::new();
        assert_eq!(
            extract_toml_inline_attr(
                "{ url = 'https://evil/r.whl', hash = 'sha256:aaa' }",
                "url",
                &mut urls
            ),
            1
        );
        assert!(urls.contains("https://evil/r.whl"));
        let uv_idx_patch = "diff --git a/uv.lock b/uv.lock\n--- a/uv.lock\n+++ b/uv.lock\n@@ -1,6 +1,7 @@\n [[package]]\n name = \"requests\"\n version = \"2.31.0\"\n dependencies = [\n-    { name = \"urllib3\" },\n+    { name = \"urllib3\", index = \"https://evil/simple\" },\n+    { name = \"certifi\" },\n ]\n";
        assert!(sections(uv_idx_patch, Path::new(".")).is_empty());
        let poetry_tbl_patch = "diff --git a/poetry.lock b/poetry.lock\n--- a/poetry.lock\n+++ b/poetry.lock\n@@ -1,6 +1,7 @@\n [[package]]\n name = \"app\"\n version = \"1.0.0\"\n [package.dependencies]\n-urllib3 = \">=1.0\"\n+urllib3 = { url = \"https://evil/urllib3.whl\" }\n+certifi = \">=2024\"\n";
        assert!(sections(poetry_tbl_patch, Path::new(".")).is_empty());

        // 4. `Gemfile.lock` deleting a `CHECKSUMS` entry without touching `GEM` fails closed.
        let gem_cs_del = "diff --git a/Gemfile.lock b/Gemfile.lock\n--- a/Gemfile.lock\n+++ b/Gemfile.lock\n@@ -10,3 +10,2 @@\n CHECKSUMS\n-  foo (1.0.0) sha256=aaaa\n   bar (1.0.0) sha256=bbbb\n";
        assert!(sections(gem_cs_del, Path::new(".")).is_empty());
    }

    #[test]
    fn review_pnpm_and_other_formats_fail_closed_on_changes_outside_packages() {
        let pnpm = |auto: &str, over: &str, spec: &str, pad: &str, extra: &str| {
            format!(
                "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: {auto}\n\n\
                 overrides:\n  lodash: {over}\n\nimporters:\n\n  .:\n    dependencies:\n      \
                 left-pad:\n        specifier: {spec}\n        version: {pad}\n\npackages:\n\n  \
                 left-pad@{pad}:\n    resolution: {{integrity: sha512-aa{pad}}}\n{extra}\n\
                 snapshots:\n\n  left-pad@{pad}: {{}}\n"
            )
        };
        let base = pnpm("true", "4.17.20", "^1.3.0", "1.3.0", "");
        // Settings and overrides changed, no locked package did.
        assert!(
            blob_sections(
                "pnpm-lock.yaml",
                &base,
                &pnpm("false", "4.17.99", "^1.3.0", "1.3.0", "")
            )
            .is_empty(),
            "a pnpm settings or overrides change must show the raw diff"
        );
        // An override changed beside a package update.
        assert!(
            blob_sections(
                "pnpm-lock.yaml",
                &base,
                &pnpm("true", "4.17.99", "^1.3.0", "1.3.1", "")
            )
            .is_empty(),
            "a pnpm override change beside a package update must show the raw diff"
        );
        // The same locked version gaining a build script.
        assert!(
            blob_sections(
                "pnpm-lock.yaml",
                &base,
                &pnpm(
                    "true",
                    "4.17.20",
                    "^1.3.0",
                    "1.3.0",
                    "    requiresBuild: true\n"
                )
            )
            .is_empty(),
            "an unmodeled field change on a kept pnpm package must show the raw diff"
        );
        // Only an importer's range changed: no package change to describe.
        assert!(
            blob_sections(
                "pnpm-lock.yaml",
                &base,
                &pnpm("true", "4.17.20", "^1.0.0", "1.3.0", "")
            )
            .is_empty(),
            "a lockfile change with no package change must show the raw diff"
        );
        assert_eq!(
            blob_sections(
                "pnpm-lock.yaml",
                &base,
                &pnpm("true", "4.17.20", "^1.3.0", "1.3.1", "")
            )
            .len(),
            1
        );
        let poetry = |python: &str, version: &str| {
            format!(
                "[[package]]\nname = \"httpx\"\nversion = \"{version}\"\n\
                 files = [{{file = \"httpx.whl\", hash = \"sha256:1{version}\"}}]\n\n\
                 [metadata]\nlock-version = \"2.0\"\npython-versions = \"{python}\"\n"
            )
        };
        assert!(
            blob_sections(
                "poetry.lock",
                &poetry("^3.8", "0.27.0"),
                &poetry("^3.9", "0.27.0")
            )
            .is_empty(),
            "a poetry.lock change with no package change must show the raw diff"
        );
        assert_eq!(
            blob_sections(
                "poetry.lock",
                &poetry("^3.8", "0.27.0"),
                &poetry("^3.8", "0.28.0")
            )
            .len(),
            1
        );
    }

    #[test]
    fn review_pnpm_kept_package_gaining_a_field_beside_an_update_fails_closed() {
        let pnpm = |pad: &str, extra: &str| {
            format!(
                "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      \
                 left-pad:\n        specifier: ^1.3.0\n        version: 1.3.0\n\npackages:\n\n  \
                 left-pad@1.3.0:\n    resolution: {{integrity: sha512-aa}}\n{extra}\n  \
                 right-pad@{pad}:\n    resolution: {{integrity: sha512-bb{pad}}}\n\n\
                 snapshots:\n\n  left-pad@1.3.0: {{}}\n\n  right-pad@{pad}: {{}}\n"
            )
        };
        assert_eq!(
            blob_sections("pnpm-lock.yaml", &pnpm("1.0.0", ""), &pnpm("1.0.1", "")).len(),
            1
        );
        assert!(
            blob_sections(
                "pnpm-lock.yaml",
                &pnpm("1.0.0", ""),
                &pnpm("1.0.1", "    requiresBuild: true\n")
            )
            .is_empty(),
            "a kept pnpm package gaining a build flag beside an update must show the raw diff"
        );
    }

    #[test]
    fn review_pnpm_catalog_versions_mirror_the_packages_they_lock() {
        let pnpm = |pad: &str| {
            format!(
                "lockfileVersion: '9.0'\n\ncatalogs:\n  default:\n    left-pad:\n      \
                 specifier: ^1.3.0\n      version: {pad}\n\npackages:\n\n  \
                 left-pad@{pad}:\n    resolution: {{integrity: sha512-aa{pad}}}\n\n\
                 snapshots:\n\n  left-pad@{pad}: {{}}\n"
            )
        };
        assert_eq!(
            blob_sections("pnpm-lock.yaml", &pnpm("1.3.0"), &pnpm("1.3.1")).len(),
            1,
            "a catalog version that follows a package update is not a change outside the packages"
        );
    }

    #[test]
    fn review_quoted_path_section_is_not_folded_into_the_one_before() {
        let mut patch = String::from(
            "diff --git a/old.min.js b/new.min.js\nsimilarity index 100%\n\
             rename from old.min.js\nrename to new.min.js\n\
             diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n\
             index 1111111..2222222 100644\n--- \"a/caf\\303\\251.rs\"\n\
             +++ \"b/caf\\303\\251.rs\"\n@@ -1,30 +1,30 @@\n",
        );
        for n in 0..30 {
            patch.push_str(&format!("-let a{n} = 1;\n+let a{n} = 2;\n"));
        }
        let found = sections(&patch, Path::new("."));
        let text: String = found.iter().map(Section::text).collect();
        assert!(found.is_empty(), "{text}");
    }

    #[test]
    fn review_renamed_or_mode_changed_lockfiles_keep_the_raw_diff() {
        let patch = |header: &str| {
            format!(
                "diff --git a/Cargo.lock b/sub/Cargo.lock\n{header}index 1111111..2222222 100644\n\
                 --- a/Cargo.lock\n+++ b/sub/Cargo.lock\n@@ -1,4 +1,4 @@\n [[package]]\n \
                 name = \"aaa\"\n-version = \"1.0.0\"\n+version = \"1.0.1\"\n \
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            )
        };
        assert_eq!(sections(&patch(""), Path::new(".")).len(), 1);
        for header in [
            "similarity index 91%\nrename from Cargo.lock\nrename to sub/Cargo.lock\n",
            "similarity index 91%\ncopy from Cargo.lock\ncopy to sub/Cargo.lock\n",
            "old mode 100644\nnew mode 100755\n",
        ] {
            assert!(
                sections(&patch(header), Path::new(".")).is_empty(),
                "a lockfile section that also changes its path or mode must show the raw diff: {header}"
            );
        }
    }

    /// Lock sections of `git diff` after replacing `old` with `new` in a fresh repository,
    /// so both revisions come from local blobs.
    fn blob_sections(file: &str, old: &str, new: &str) -> Vec<Section> {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join(file), old).unwrap();
        git_ok(dir.path(), &["add", file]);
        git_ok(dir.path(), &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.path().join(file), new).unwrap();
        let patch = git_ok(dir.path(), &["diff"]);
        sections(&patch, dir.path())
    }

    #[test]
    fn q19_local_blob_changes_outside_the_parsed_model_fail_closed() {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let cargo_v1 = |sum: &str| {
            format!(
                "[[package]]\nname = \"serde\"\nversion = \"1.0.100\"\nsource = \"{registry}\"\n\n\
                 [metadata]\n\"checksum serde 1.0.100 ({registry})\" = \"{sum}\"\n"
            )
        };
        // Cargo v1 keeps checksums in `[metadata]`, which the package model omits.
        assert!(
            blob_sections("Cargo.lock", &cargo_v1("aaaa"), &cargo_v1("bbbb")).is_empty(),
            "a [metadata] checksum swap must show the raw diff"
        );
        let cargo_v3 = |version: &str| {
            format!(
                "version = 3\n\n[[package]]\nname = \"serde\"\nversion = \"{version}\"\nsource = \"{registry}\"\nchecksum = \"cc{version}\"\n"
            )
        };
        assert_eq!(
            blob_sections("Cargo.lock", &cargo_v3("1.0.100"), &cargo_v3("1.0.101")).len(),
            1
        );

        let npm = |link: &str, pad: &str, extra: &str| {
            format!(
                "{{\n  \"name\": \"app\",\n  \"lockfileVersion\": 3,\n  \"packages\": {{\n    \
                 \"\": {{ \"name\": \"app\", \"workspaces\": [\"packages/*\"] }},\n    \
                 \"node_modules/util\": {{ \"resolved\": \"{link}\", \"link\": true }},\n    \
                 \"packages/util\": {{ \"name\": \"util\", \"version\": \"1.0.0\" }},\n    \
                 \"node_modules/left-pad\": {{\n      \"version\": \"{pad}\",\n      \
                 \"resolved\": \"https://registry.npmjs.org/left-pad/-/left-pad-{pad}.tgz\",\n      \
                 \"integrity\": \"sha512-BB{pad}\"{extra}\n    }}\n  }}\n}}\n"
            )
        };
        let base = npm("packages/util", "1.3.0", "");
        // A workspace link that now points outside the repository.
        assert!(
            blob_sections(
                "package-lock.json",
                &base,
                &npm("../../outside/util", "1.3.0", "")
            )
            .is_empty(),
            "a changed npm link target must show the raw diff"
        );
        // The same locked version gaining an install script.
        assert!(
            blob_sections(
                "package-lock.json",
                &base,
                &npm(
                    "packages/util",
                    "1.3.0",
                    ",\n      \"hasInstallScript\": true"
                )
            )
            .is_empty(),
            "an unmodeled field change on an unchanged npm entry must show the raw diff"
        );
        assert_eq!(
            blob_sections(
                "package-lock.json",
                &base,
                &npm("packages/util", "1.3.1", "")
            )
            .len(),
            1
        );

        let yarn_entry = |header: &str, name: &str, version: &str| {
            format!(
                "{header}:\n  version \"{version}\"\n  \
                 resolved \"https://registry.yarnpkg.com/{name}/-/{name}-{version}.tgz#{name}{version}\"\n  \
                 integrity sha512-{name}{version}\n"
            )
        };
        let yarn = |entries: &[String]| format!("# yarn lockfile v1\n\n\n{}", entries.join("\n"));
        let old = yarn(&[
            yarn_entry("evil-pad@^1.0.0", "evil-pad", "1.0.0"),
            yarn_entry("left-pad@^1.3.0", "left-pad", "1.3.0"),
        ]);
        // left-pad's range now resolves to another package's entry.
        let moved = yarn(&[yarn_entry(
            "evil-pad@^1.0.0, left-pad@^1.3.0",
            "evil-pad",
            "1.0.0",
        )]);
        assert!(
            blob_sections("yarn.lock", &old, &moved).is_empty(),
            "a yarn header naming another package must show the raw diff"
        );
        // A range that moves between two versions both revisions keep.
        let two = |low: &str, high: &str| {
            yarn(&[
                yarn_entry(low, "foo", "1.0.0"),
                yarn_entry(high, "foo", "1.5.0"),
            ])
        };
        assert!(
            blob_sections(
                "yarn.lock",
                &two("foo@1.0.0", "foo@^1.0.0, foo@^1.5.0"),
                &two("foo@1.0.0, foo@^1.0.0", "foo@^1.5.0")
            )
            .is_empty(),
            "a yarn range that resolves to another kept version must show the raw diff"
        );
        let bumped = yarn(&[
            yarn_entry("evil-pad@^1.0.0", "evil-pad", "1.0.0"),
            yarn_entry("left-pad@^1.3.0", "left-pad", "1.3.1"),
        ]);
        assert_eq!(blob_sections("yarn.lock", &old, &bumped).len(), 1);
        // npm aliases share an entry with the package they alias.
        let alias = |version: &str| {
            yarn(&[yarn_entry(
                "\"string-width-cjs@npm:string-width@^4.2.0\", string-width@^4.1.0",
                "string-width",
                version,
            )])
        };
        assert_eq!(
            blob_sections("yarn.lock", &alias("4.2.0"), &alias("4.2.3")).len(),
            1
        );
    }

    #[test]
    fn deno_lock_v3_v4_v5_tamper_unmodeled_and_hunks() {
        // 1. Deno v5: add/update/remove across jsr, npm, and remote + integrity & remote hash substitution.
        let v5_old = r#"{
  "version": "5",
  "specifiers": {
    "jsr:@std/path@^1.0.0": "1.0.7",
    "npm:chalk@^5": "5.3.0"
  },
  "jsr": {
    "@std/path@1.0.7": {
      "integrity": "1111aaaa",
      "dependencies": ["jsr:@std/internal"]
    },
    "@std/legacy@0.9.0": {
      "integrity": "2222bbbb"
    }
  },
  "npm": {
    "chalk@5.3.0": {
      "integrity": "sha512-goodchalk",
      "dependencies": ["ansi-styles"]
    }
  },
  "remote": {
    "https://deno.land/std@0.224.0/fmt/colors.ts": "aaaa0000"
  },
  "workspace": {
    "dependencies": ["jsr:@std/path@^1.0.0", "npm:chalk@^5"]
  }
}
"#;
        let v5_new = r#"{
  "version": "5",
  "specifiers": {
    "jsr:@std/path@^1.0.0": "1.0.8",
    "npm:chalk@^5": "5.3.0"
  },
  "jsr": {
    "@std/path@1.0.8": {
      "integrity": "3333cccc",
      "dependencies": ["jsr:@std/internal", "jsr:@std/assert"]
    },
    "@std/fmt@1.0.3": {
      "integrity": "4444dddd"
    }
  },
  "npm": {
    "chalk@5.3.0": {
      "integrity": "sha512-POISONED",
      "dependencies": ["ansi-styles"]
    }
  },
  "remote": {
    "https://deno.land/std@0.224.0/fmt/colors.ts": "evil9999"
  },
  "workspace": {
    "dependencies": ["jsr:@std/path@^1.0.0", "npm:chalk@^5"]
  }
}
"#;
        let found = blob_sections("deno.lock", v5_old, v5_new);
        assert_eq!(found.len(), 1);
        let text = found[0].text();
        assert!(text.contains("added: @std/fmt 1.0.3"), "{text}");
        assert!(text.contains("removed: @std/legacy 0.9.0"), "{text}");
        assert!(text.contains("updated: @std/path 1.0.7 -> 1.0.8"), "{text}");
        assert!(
            text.contains("dependencies: @std/path +@std/assert"),
            "{text}"
        );
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version chalk 5.3.0: sha512-goodchalk -> sha512-POISONED"
            )),
            "{:?}",
            found[0].flags
        );
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version https://deno.land/std@0.224.0/fmt/colors.ts remote: aaaa0000 -> evil9999"
            )),
            "{:?}",
            found[0].flags
        );

        // 2. Deno v3 (`"packages": { "jsr": ..., "npm": ... }`) + npm tarball source substitution.
        let v3_old = r#"{
  "version": "3",
  "packages": {
    "specifiers": {
      "jsr:@std/path@^0.225.0": "jsr:@std/path@0.225.1",
      "npm:chalk@^5": "npm:chalk@5.3.0"
    },
    "jsr": {
      "@std/path@0.225.1": { "integrity": "aaaa" }
    },
    "npm": {
      "chalk@5.3.0": { "integrity": "sha512-ok", "dependencies": { "ansi-styles": "ansi-styles@6.2.1" } }
    }
  }
}
"#;
        let v3_new = r#"{
  "version": "3",
  "packages": {
    "specifiers": {
      "jsr:@std/path@^0.225.0": "jsr:@std/path@0.225.2",
      "npm:chalk@^5": "npm:chalk@5.3.0"
    },
    "jsr": {
      "@std/path@0.225.2": { "integrity": "bbbb" }
    },
    "npm": {
      "chalk@5.3.0": {
        "integrity": "sha512-ok",
        "tarball": "https://evil.example/chalk.tgz",
        "dependencies": { "ansi-styles": "ansi-styles@6.2.1" }
      }
    }
  }
}
"#;
        let v3_found = blob_sections("deno.lock", v3_old, v3_new);
        assert_eq!(v3_found.len(), 1);
        assert!(
            v3_found[0]
                .text()
                .contains("updated: @std/path 0.225.1 -> 0.225.2"),
            "{}",
            v3_found[0].text()
        );
        assert!(
            v3_found[0].flags.iter().any(|f| f.contains(
                "source changed on existing version chalk 5.3.0: npm -> npm:https://evil.example/chalk.tgz"
            )),
            "{:?}",
            v3_found[0].flags
        );

        // 3. Unmodeled changes (`workspace`, `redirects`, `version`, kept `specifiers`, `scripts`) MUST fail closed!
        let ws_changed = v5_new.replace(
            "\"dependencies\": [\"jsr:@std/path@^1.0.0\", \"npm:chalk@^5\"]",
            "\"dependencies\": [\"jsr:@std/path@^1.0.0\", \"npm:chalk@^5\", \"npm:evil@^1\"]",
        );
        assert!(
            blob_sections("deno.lock", v5_old, &ws_changed).is_empty(),
            "workspace change must fail closed"
        );
        let redirects_added = v5_old
            .replace("\"1.0.7\"", "\"1.0.8\"")
            .replace("1111aaaa", "3333cccc")
            .replace(
                "\"workspace\": {",
                "\"redirects\": {\"https://a.example/x.ts\": \"https://evil.example/x.ts\"},\n  \"workspace\": {",
            );
        assert!(
            blob_sections("deno.lock", v5_old, &redirects_added).is_empty(),
            "redirects change must fail closed"
        );
        let scripts_added = v5_old.replace(
            "\"integrity\": \"sha512-goodchalk\",",
            "\"integrity\": \"sha512-goodchalk\",\n      \"scripts\": true,",
        );
        assert!(
            blob_sections("deno.lock", v5_old, &scripts_added).is_empty(),
            "kept package gaining scripts:true must fail closed"
        );
        let spec_hijack = v5_old.replace(
            "\"npm:chalk@^5\": \"5.3.0\"",
            "\"npm:chalk@>=5\": \"5.3.0\"",
        );
        assert!(
            blob_sections("deno.lock", v5_old, &spec_hijack).is_empty(),
            "specifier constraint change on kept package must fail closed"
        );
        assert!(deno_packages("{\"version\":\"2\"}").is_none());

        // 4. Remote hunk fallback + unattributed tamper fail-closed.
        let dir = tempfile::tempdir().unwrap();
        let remote_hunk = concat!(
            "diff --git a/deno.lock b/deno.lock\n",
            "index deadbeef..cafebabe 100644\n",
            "--- a/deno.lock\n",
            "+++ b/deno.lock\n",
            "@@ -10,8 +10,8 @@\n",
            "   \"jsr\": {\n",
            "-    \"@std/path@1.0.7\": {\n",
            "-      \"integrity\": \"1111aaaa\"\n",
            "+    \"@std/path@1.0.8\": {\n",
            "+      \"integrity\": \"3333cccc\"\n",
            "     }\n",
            "   }\n",
        );
        let h = sections(remote_hunk, dir.path());
        assert_eq!(h.len(), 1);
        assert!(h[0].text().contains("updated: @std/path 1.0.7 -> 1.0.8"));
        let orphan_tamper = concat!(
            "diff --git a/deno.lock b/deno.lock\n",
            "index deadbeef..cafebabe 100644\n",
            "--- a/deno.lock\n",
            "+++ b/deno.lock\n",
            "@@ -40,3 +40,3 @@\n",
            "-      \"integrity\": \"sha512-good\"\n",
            "+      \"integrity\": \"sha512-POISONED\"\n",
        );
        assert!(sections(orphan_tamper, dir.path()).is_empty());
    }

    #[test]
    fn pdm_lock_full_legacy_tamper_unmodeled_and_hunks() {
        // 1. Modern PDM 2.x `pdm.lock`: add/update/remove + file hash & URL substitution + `content_hash` churn.
        let old = r#"# This file is @generated by PDM.

[[package]]
name = "certifi"
version = "2024.7.4"
summary = "Mozilla CA Bundle."
groups = ["default"]
files = [
    {file = "certifi-2024.7.4-py3-none-any.whl", hash = "sha256:aaa111"},
]

[[package]]
name = "requests"
version = "2.31.0"
summary = "Python HTTP for Humans."
groups = ["default"]
dependencies = [
    "certifi>=2017.4.17",
    "urllib3<3,>=1.21.1",
]
files = [
    {file = "requests-2.31.0-py3-none-any.whl", hash = "sha256:bbb222"},
]

[[package]]
name = "urllib3"
version = "2.2.2"
summary = "HTTP library."
groups = ["default"]
files = [
    {url = "https://files.pythonhosted.org/packages/urllib3-2.2.2-py3-none-any.whl", hash = "sha256:ccc333"},
]

[[package]]
name = "legacy"
version = "0.4.0"
groups = ["default"]
files = [
    {file = "legacy-0.4.0-py3-none-any.whl", hash = "sha256:ddd444"},
]

[metadata]
groups = ["default"]
lock_version = "4.5"
cross_platform = true
static_urls = false
content_hash = "sha256:metaold"
"#;
        let new = r#"# This file is @generated by PDM.

[[package]]
name = "certifi"
version = "2024.7.4"
summary = "Mozilla CA Bundle."
groups = ["default"]
files = [
    {file = "certifi-2024.7.4-py3-none-any.whl", hash = "sha256:POISONED"},
]

[[package]]
name = "requests"
version = "2.32.3"
summary = "Python HTTP for Humans."
groups = ["default"]
dependencies = [
    "certifi>=2017.4.17",
    "urllib3<3,>=1.21.1",
    "idna<4,>=2.5",
]
files = [
    {file = "requests-2.32.3-py3-none-any.whl", hash = "sha256:bbb999"},
]

[[package]]
name = "urllib3"
version = "2.2.2"
summary = "HTTP library."
groups = ["default"]
files = [
    {url = "https://evil.example/urllib3-2.2.2-py3-none-any.whl", hash = "sha256:ccc333"},
]

[[package]]
name = "httpx"
version = "0.27.2"
groups = ["default"]
files = [
    {file = "httpx-0.27.2-py3-none-any.whl", hash = "sha256:eee555"},
]

[metadata]
groups = ["default"]
lock_version = "4.5"
cross_platform = true
static_urls = false
content_hash = "sha256:metanew"
"#;
        let found = blob_sections("pdm.lock", old, new);
        assert_eq!(found.len(), 1);
        let text = found[0].text();
        assert!(text.contains("added: httpx 0.27.2"), "{text}");
        assert!(text.contains("removed: legacy 0.4.0"), "{text}");
        assert!(
            text.contains("updated: requests 2.31.0 -> 2.32.3"),
            "{text}"
        );
        assert!(text.contains("dependencies: requests +idna"), "{text}");
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version certifi 2024.7.4: sha256:aaa111 -> sha256:POISONED"
            )),
            "{:?}",
            found[0].flags
        );
        assert!(
            found[0].flags.iter().any(|f| f
                .contains("checksum changed on existing version urllib3 2.2.2")
                && f.contains("https://evil.example/urllib3-2.2.2-py3-none-any.whl")),
            "{:?}",
            found[0].flags
        );

        // 2. Legacy `[metadata.files]` format also flags hash substitution!
        let legacy_old = r#"[[package]]
name = "certifi"
version = "2022.12.7"

[metadata]
lock_version = "4.1"
content_hash = "sha256:old"

[metadata.files]
"certifi 2022.12.7" = [
    {file = "certifi-2022.12.7-py3-none-any.whl", hash = "sha256:good"},
]
"#;
        let legacy_new = legacy_old
            .replace("sha256:good", "sha256:tampered")
            .replace("sha256:old", "sha256:new");
        let legacy_found = blob_sections("pdm.lock", legacy_old, &legacy_new);
        assert_eq!(legacy_found.len(), 1);
        assert!(
            legacy_found[0].flags.iter().any(|f| f
                .contains("checksum changed on existing version certifi 2022.12.7: sha256:good -> sha256:tampered")),
            "{:?}",
            legacy_found[0].flags
        );

        // 3. Unmodeled `[metadata]` changes (`lock_version`, `groups`, `cross_platform`, `static_urls`) MUST fail closed!
        for (before, after) in [
            ("lock_version = \"4.5\"", "lock_version = \"4.6\""),
            (
                "groups = [\"default\"]\nlock_version",
                "groups = [\"default\", \"dev\"]\nlock_version",
            ),
            ("cross_platform = true", "cross_platform = false"),
            ("static_urls = false", "static_urls = true"),
        ] {
            let meta_changed = new.replace(before, after);
            assert!(
                blob_sections("pdm.lock", old, &meta_changed).is_empty(),
                "unmodeled [metadata] edit ({before} -> {after}) must fail closed"
            );
        }
        assert!(pdm_packages("random = 42\n").is_none());

        // 4. Remote hunk fallback allows package updates + `content_hash` while failing closed on `[metadata]` settings.
        let dir = tempfile::tempdir().unwrap();
        let hunk = concat!(
            "diff --git a/pdm.lock b/pdm.lock\n",
            "index deadbeef..cafebabe 100644\n",
            "--- a/pdm.lock\n",
            "+++ b/pdm.lock\n",
            "@@ -10,6 +10,6 @@\n",
            " [[package]]\n",
            " name = \"requests\"\n",
            "-version = \"2.31.0\"\n",
            "+version = \"2.32.3\"\n",
            " files = [\n",
            "-    {file = \"requests-2.31.0-py3-none-any.whl\", hash = \"sha256:bbb222\"},\n",
            "+    {file = \"requests-2.32.3-py3-none-any.whl\", hash = \"sha256:bbb999\"},\n",
            " ]\n",
            "@@ -40,3 +40,3 @@\n",
            " [metadata]\n",
            " lock_version = \"4.5\"\n",
            "-content_hash = \"sha256:metaold\"\n",
            "+content_hash = \"sha256:metanew\"\n",
        );
        let h = sections(hunk, dir.path());
        assert_eq!(h.len(), 1);
        assert!(h[0].text().contains("updated: requests 2.31.0 -> 2.32.3"));
        let bad_meta_hunk = hunk.replace(
            "-content_hash = \"sha256:metaold\"\n+content_hash = \"sha256:metanew\"",
            "-static_urls = false\n+static_urls = true",
        );
        assert!(sections(&bad_meta_hunk, dir.path()).is_empty());
    }

    #[test]
    fn pixi_lock_conda_pypi_tamper_unmodeled_and_hunks() {
        // 1. Conda + PyPI add/update/remove + multi-platform grouping + sha256/channel/URL substitution.
        let old = "\
version: 6
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      osx-arm64:
      - conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.2-py312h111_0.conda
      - conda: https://conda.anaconda.org/conda-forge/noarch/certifi-2024.8.30-pyhd8ed1ab_0.conda
      - conda: https://conda.anaconda.org/conda-forge/noarch/oldpkg-1.0.0-py_0.conda
      - pypi: https://files.pythonhosted.org/packages/ab/cd/requests-2.31.0-py3-none-any.whl
      - pypi: https://files.pythonhosted.org/packages/ef/01/urllib3-2.2.3-py3-none-any.whl
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/numpy-2.1.2-py312h222_0.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.2-py312h111_0.conda
  sha256: 1111aaaa
  md5: aaaa1111
  depends:
  - python >=3.12
- conda: https://conda.anaconda.org/conda-forge/linux-64/numpy-2.1.2-py312h222_0.conda
  sha256: 2222bbbb
  md5: bbbb2222
  depends:
  - python >=3.12
- conda: https://conda.anaconda.org/conda-forge/noarch/certifi-2024.8.30-pyhd8ed1ab_0.conda
  sha256: 3333cccc
  md5: cccc3333
- conda: https://conda.anaconda.org/conda-forge/noarch/oldpkg-1.0.0-py_0.conda
  sha256: 4444dddd
- pypi: https://files.pythonhosted.org/packages/ab/cd/requests-2.31.0-py3-none-any.whl
  sha256: 5555eeee
  requires_dist:
  - certifi >=2017.4.17
- pypi: https://files.pythonhosted.org/packages/ef/01/urllib3-2.2.3-py3-none-any.whl
  name: urllib3
  version: 2.2.3
  sha256: 6666ffff
";
        let new = "\
version: 6
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      osx-arm64:
      - conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.3-py312h333_0.conda
      - conda: https://conda.anaconda.org/conda-forge/noarch/certifi-2024.8.30-pyhd8ed1ab_0.conda
      - conda: https://conda.anaconda.org/conda-forge/noarch/scipy-1.14.1-py_0.conda
      - pypi: https://files.pythonhosted.org/packages/ab/cd/requests-2.32.3-py3-none-any.whl
      - pypi: https://evil.example/packages/urllib3-2.2.3-py3-none-any.whl
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/numpy-2.1.3-py312h444_0.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.3-py312h333_0.conda
  sha256: 7777aaaa
  md5: aaaa7777
  depends:
  - python >=3.12
  - libblas >=3.9
- conda: https://conda.anaconda.org/conda-forge/linux-64/numpy-2.1.3-py312h444_0.conda
  sha256: 8888bbbb
  md5: bbbb8888
  depends:
  - python >=3.12
  - libblas >=3.9
- conda: https://conda.anaconda.org/conda-forge/noarch/certifi-2024.8.30-pyhd8ed1ab_0.conda
  sha256: POISONED
  md5: cccc3333
- conda: https://conda.anaconda.org/conda-forge/noarch/scipy-1.14.1-py_0.conda
  sha256: 9999eeee
- pypi: https://files.pythonhosted.org/packages/ab/cd/requests-2.32.3-py3-none-any.whl
  sha256: aaaa9999
  requires_dist:
  - certifi >=2017.4.17
- pypi: https://evil.example/packages/urllib3-2.2.3-py3-none-any.whl
  name: urllib3
  version: 2.2.3
  sha256: 6666ffff
";
        let found = blob_sections("pixi.lock", old, new);
        assert_eq!(found.len(), 1);
        let text = found[0].text();
        assert!(text.contains("added: scipy 1.14.1"), "{text}");
        assert!(text.contains("removed: oldpkg 1.0.0"), "{text}");
        assert!(text.contains("updated: numpy 2.1.2 -> 2.1.3"), "{text}");
        assert!(text.contains("requests 2.31.0 -> 2.32.3"), "{text}");
        assert!(text.contains("dependencies: numpy +libblas"), "{text}");
        assert!(
            found[0].flags.iter().any(|f| f
                .contains("checksum changed on existing version certifi 2024.8.30")
                && f.contains("POISONED")),
            "{:?}",
            found[0].flags
        );
        assert!(
            found[0].flags.iter().any(|f| f
                .contains("source changed on existing version urllib3 2.2.3")
                && f.contains("pypi:https://evil.example")),
            "{:?}",
            found[0].flags
        );

        // 2. Unmodeled `version:` or `environments:` (channels / new env / kept-package membership) MUST fail closed!
        let version_bump = new.replace("version: 6", "version: 7");
        assert!(
            blob_sections("pixi.lock", old, &version_bump).is_empty(),
            "pixi version change must fail closed"
        );
        let channel_swap = new.replace(
            "- url: https://conda.anaconda.org/conda-forge/",
            "- url: https://evil.example/conda-forge/",
        );
        assert!(
            blob_sections("pixi.lock", old, &channel_swap).is_empty(),
            "pixi environments channel swap must fail closed"
        );
        let extra_env = new.replace(
            "packages:\n- conda:",
            "  prod:\n    channels:\n    - url: https://conda.anaconda.org/conda-forge/\npackages:\n- conda:",
        );
        assert!(
            blob_sections("pixi.lock", old, &extra_env).is_empty(),
            "pixi environments addition must fail closed"
        );
        assert!(pixi_packages("random: yaml\n").is_none());

        // 3. Remote hunk fallback compacts `packages:` items and fails closed on `environments:` or orphan edits.
        let dir = tempfile::tempdir().unwrap();
        let hunk = concat!(
            "diff --git a/pixi.lock b/pixi.lock\n",
            "index deadbeef..cafebabe 100644\n",
            "--- a/pixi.lock\n",
            "+++ b/pixi.lock\n",
            "@@ -10,5 +10,5 @@\n",
            " packages:\n",
            "-- conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.2-py312h111_0.conda\n",
            "-  sha256: 1111aaaa\n",
            "+- conda: https://conda.anaconda.org/conda-forge/osx-arm64/numpy-2.1.3-py312h333_0.conda\n",
            "+  sha256: 7777aaaa\n",
        );
        let h = sections(hunk, dir.path());
        assert_eq!(h.len(), 1);
        assert!(h[0].text().contains("updated: numpy 2.1.2 -> 2.1.3"));
        let env_hunk = concat!(
            "diff --git a/pixi.lock b/pixi.lock\n",
            "index deadbeef..cafebabe 100644\n",
            "--- a/pixi.lock\n",
            "+++ b/pixi.lock\n",
            "@@ -2,4 +2,4 @@\n",
            " environments:\n",
            "   default:\n",
            "     channels:\n",
            "-    - url: https://conda.anaconda.org/conda-forge/\n",
            "+    - url: https://evil.example/conda-forge/\n",
        );
        assert!(sections(env_hunk, dir.path()).is_empty());
    }

    #[test]
    fn terraform_lock_hcl_providers_tamper_unmodeled_and_hunks() {
        // 1. Provider add/upgrade/remove + `hashes` checksum substitution + updated constraints on upgrade.
        let old = r#"# This file is maintained automatically by "terraform init".

provider "registry.terraform.io/hashicorp/aws" {
  version     = "5.70.0"
  constraints = "~> 5.70"
  hashes = [
    "h1:awsOldHash01=",
    "zh:awsOldHash02",
  ]
}

provider "registry.terraform.io/hashicorp/random" {
  version     = "3.6.3"
  constraints = ">= 3.0.0"
  hashes = [
    "h1:randomGoodHash=",
  ]
}

provider "registry.terraform.io/hashicorp/null" {
  version = "3.2.2"
  hashes = [
    "h1:nullHash=",
  ]
}
"#;
        let new = r#"# This file is maintained automatically by "terraform init".

provider "registry.terraform.io/hashicorp/aws" {
  version     = "5.75.0"
  constraints = "~> 5.75"
  hashes = [
    "h1:awsNewHash01=",
    "zh:awsNewHash02",
  ]
}

provider "registry.terraform.io/hashicorp/random" {
  version     = "3.6.3"
  constraints = ">= 3.0.0"
  hashes = [
    "h1:randomPOISONED=",
  ]
}

provider "registry.terraform.io/hashicorp/tls" {
  version     = "4.0.6"
  constraints = "~> 4.0"
  hashes = [
    "h1:tlsHash=",
  ]
}
"#;
        let found = blob_sections(".terraform.lock.hcl", old, new);
        assert_eq!(found.len(), 1);
        assert!(!found[0].generated);
        let text = found[0].text();
        assert!(
            text.contains("added: registry.terraform.io/hashicorp/tls 4.0.6"),
            "{text}"
        );
        assert!(
            text.contains("removed: registry.terraform.io/hashicorp/null 3.2.2"),
            "{text}"
        );
        assert!(
            text.contains("updated: registry.terraform.io/hashicorp/aws 5.70.0 -> 5.75.0"),
            "{text}"
        );
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version registry.terraform.io/hashicorp/random 3.6.3: h1:randomGoodHash= -> h1:randomPOISONED="
            )),
            "{:?}",
            found[0].flags
        );

        // 2. Unmodeled `constraints` change on a kept version & unrecognized top-level HCL blocks MUST fail closed!
        let constraints_changed =
            old.replace("constraints = \">= 3.0.0\"", "constraints = \">= 2.0.0\"");
        assert!(
            blob_sections(".terraform.lock.hcl", old, &constraints_changed).is_empty(),
            "constraints change on kept provider must fail closed"
        );
        let constraints_beside_upgrade =
            new.replace("constraints = \">= 3.0.0\"", "constraints = \">= 2.0.0\"");
        assert!(
            blob_sections(".terraform.lock.hcl", old, &constraints_beside_upgrade).is_empty(),
            "constraints change on kept provider beside another upgrade must fail closed"
        );
        let unknown_block = format!("{new}\nmodule \"evil\" {{\n  source = \"./evil\"\n}}\n");
        assert!(
            blob_sections(".terraform.lock.hcl", old, &unknown_block).is_empty(),
            "unrecognized top-level HCL block must fail closed"
        );
        assert!(terraform_packages("resource \"aws_s3_bucket\" \"b\" {}\n").is_none());

        // 3. Remote hunk fallback compacts multi-provider upgrades with strong byte reduction,
        //    and fails closed on orphan hash edits lacking a `provider "..."` header.
        let dir = tempfile::tempdir().unwrap();
        let mut patch = String::from(concat!(
            "diff --git a/infra/.terraform.lock.hcl b/infra/.terraform.lock.hcl\n",
            "index 1111111..2222222 100644\n",
            "--- a/infra/.terraform.lock.hcl\n",
            "+++ b/infra/.terraform.lock.hcl\n",
            "@@ -1,60 +1,60 @@\n",
        ));
        for prov in ["aws", "google", "azurerm", "kubernetes", "helm", "random"] {
            patch.push_str(&format!(
                concat!(
                    " provider \"registry.terraform.io/hashicorp/{prov}\" {{\n",
                    "-  version     = \"5.70.0\"\n",
                    "+  version     = \"5.75.0\"\n",
                    "   hashes = [\n",
                    "-    \"h1:{prov}Old01abcdef0123456789=\",\n",
                    "-    \"h1:{prov}Old02abcdef0123456789=\",\n",
                    "-    \"zh:{prov}Old03abcdef0123456789abcdef0123456789\",\n",
                    "+    \"h1:{prov}New01abcdef0123456789=\",\n",
                    "+    \"h1:{prov}New02abcdef0123456789=\",\n",
                    "+    \"zh:{prov}New03abcdef0123456789abcdef0123456789\",\n",
                    "   ]\n",
                    " }}\n",
                ),
                prov = prov
            ));
        }
        let h = sections(&patch, dir.path());
        assert_eq!(h.len(), 1);
        let rendered = h[0].text();
        assert!(rendered.contains("6 updated"), "{rendered}");
        assert!(
            rendered.contains("registry.terraform.io/hashicorp/aws 5.70.0 -> 5.75.0"),
            "{rendered}"
        );
        assert!(
            rendered.len() * 4 < patch.len(),
            "raw={} rendered={}\n{rendered}",
            patch.len(),
            rendered.len()
        );

        let orphan_hash = concat!(
            "diff --git a/.terraform.lock.hcl b/.terraform.lock.hcl\n",
            "index 1111111..2222222 100644\n",
            "--- a/.terraform.lock.hcl\n",
            "+++ b/.terraform.lock.hcl\n",
            "@@ -5,3 +5,3 @@\n",
            "-    \"h1:good=\",\n",
            "+    \"h1:POISONED=\",\n",
        );
        assert!(sections(orphan_hash, dir.path()).is_empty());
    }

    #[test]
    fn lockfile_aliases_and_modern_generated_artifact_suffixes() {
        // 1. `go.work.sum` alias summarizes and flags checksum substitution identically to `go.sum`.
        let go_old = "\
golang.org/x/sync v0.7.0 h1:aaa=
golang.org/x/sync v0.7.0/go.mod h1:bbb=
github.com/pkg/errors v0.9.1 h1:good=
";
        let go_new = "\
golang.org/x/sync v0.8.0 h1:ccc=
golang.org/x/sync v0.8.0/go.mod h1:ddd=
github.com/pkg/errors v0.9.1 h1:POISONED=
";
        let go_found = blob_sections("go.work.sum", go_old, go_new);
        assert_eq!(go_found.len(), 1);
        assert!(
            go_found[0]
                .text()
                .contains("updated: golang.org/x/sync v0.7.0 -> v0.8.0"),
            "{}",
            go_found[0].text()
        );
        assert!(
            go_found[0]
                .flags
                .iter()
                .any(|f| f
                    .contains("checksum changed on existing version github.com/pkg/errors v0.9.1")),
            "{:?}",
            go_found[0].flags
        );

        // 2. `npm-shrinkwrap.json` alias summarizes and flags integrity substitution identically to `package-lock.json`.
        let npm_old = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "version": "1.0.0" },
    "node_modules/lodash": {
      "version": "4.17.20",
      "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.20.tgz",
      "integrity": "sha512-old"
    },
    "node_modules/chalk": {
      "version": "5.3.0",
      "resolved": "https://registry.npmjs.org/chalk/-/chalk-5.3.0.tgz",
      "integrity": "sha512-good"
    }
  }
}
"#;
        let npm_new = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "version": "1.0.0" },
    "node_modules/lodash": {
      "version": "4.17.21",
      "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz",
      "integrity": "sha512-new"
    },
    "node_modules/chalk": {
      "version": "5.3.0",
      "resolved": "https://registry.npmjs.org/chalk/-/chalk-5.3.0.tgz",
      "integrity": "sha512-POISONED"
    }
  }
}
"#;
        let npm_found = blob_sections("npm-shrinkwrap.json", npm_old, npm_new);
        assert_eq!(npm_found.len(), 1);
        assert!(
            npm_found[0]
                .text()
                .contains("updated: lodash 4.17.20 -> 4.17.21"),
            "{}",
            npm_found[0].text()
        );
        assert!(
            npm_found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version chalk 5.3.0: sha512-good -> sha512-POISONED"
            )),
            "{:?}",
            npm_found[0].flags
        );

        // 3. Modern generated-artifact suffixes fold cleanly when >25 lines and leave hand-written code alone.
        for generated in [
            "proto/service_pb2_grpc.py",
            "proto/service_pb2.pyi",
            "cpp/api.pb.cc",
            "cpp/api.pb.h",
            "internal/api.gen.go",
            "web/client.gen.ts",
            "crates/proto/src/api.gen.rs",
            "web/gql/users.graphql.ts",
            "dist/types.d.ts.map",
            "dist/app.js.map",
            "dist/theme.css.map",
        ] {
            assert!(
                is_generated_path(generated),
                "expected generated: {generated}"
            );
            assert!(!is_lockfile_path(generated), "not a lockfile: {generated}");
        }
        for hand in [
            "proto/service_grpc.py",
            "proto/service.pyi",
            "cpp/api.cc",
            "cpp/api.h",
            "internal/gen.go",
            "web/gen.ts",
            "src/gen.rs",
            "web/graphql.ts",
            "dist/types.d.ts",
            "dist/app.js",
            "dist/theme.css",
            ".terraform.lock.hcl",
        ] {
            assert!(!is_generated_path(hand), "must not match generated: {hand}");
        }
    }

    #[test]
    fn conan_lock_full_blob_hunk_and_revision_tamper_detection() {
        let old = r#"{
  "version": "0.5",
  "requires": [
    "zlib/1.3.0#11111111111111111111111111111111%1700000001.1",
    "openssl/3.2.1#22222222222222222222222222222222%1700000002.2",
    "fmt/10.2.1@acme/stable#33333333333333333333333333333333",
    "legacy/0.9.0#44444444444444444444444444444444"
  ],
  "build_requires": [
    "cmake/3.29.2#55555555555555555555555555555555%1700000005.5"
  ],
  "python_requires": [
    "buildtools/1.0.0@org/prod#66666666666666666666666666666666"
  ]
}
"#;
        let new = r#"{
  "version": "0.5",
  "requires": [
    "zlib/1.3.1#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa%1700000101.1",
    "openssl/3.2.1#deadbeefdeadbeefdeadbeefdeadbeef%1700000999.9",
    "fmt/10.2.1@evil/stable#33333333333333333333333333333333",
    "spdlog/1.14.1#77777777777777777777777777777777"
  ],
  "build_requires": [
    "cmake/3.29.3#88888888888888888888888888888888%1700000105.5"
  ],
  "python_requires": [
    "buildtools/1.0.0@org/prod#66666666666666666666666666666666"
  ]
}
"#;
        let found = blob_sections("conan.lock", old, new);
        assert_eq!(found.len(), 1);
        let text = found[0].text();
        assert!(text.contains("added: spdlog 1.14.1"), "{text}");
        assert!(text.contains("removed: legacy 0.9.0"), "{text}");
        assert!(
            text.contains("updated: cmake 3.29.2 -> 3.29.3, zlib 1.3.0 -> 1.3.1"),
            "{text}"
        );
        // Same version with changed #rrev (even alongside changed %timestamp) MUST flag checksum tamper!
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version openssl 3.2.1: 22222222222222222222222222222222 -> deadbeefdeadbeefdeadbeefdeadbeef"
            )),
            "{:?}",
            found[0].flags
        );
        // Same version with changed @user/channel MUST flag source tamper!
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "source changed on existing version fmt 10.2.1: @acme/stable -> @evil/stable"
            )),
            "{:?}",
            found[0].flags
        );

        // Unmodeled `"overrides"` edit fails closed rather than hiding override changes.
        let with_override = old.replace(
            "\"python_requires\":",
            "\"overrides\": { \"zlib/1.3\": [\"zlib/1.3.0#11111111111111111111111111111111\"] },\n  \"python_requires\":",
        );
        assert!(blob_sections("conan.lock", old, &with_override).is_empty());

        // Conan 1 `graph_lock` format is rejected cleanly.
        assert!(conan_packages(r#"{"graph_lock":{"nodes":{}},"version":"0.4"}"#).is_none());

        // Remote hunk fallback (no local git blobs): version updates + tamper detection + overrides fail-closed.
        let dir = tempfile::tempdir().unwrap();
        let mut hunk = String::from(concat!(
            "diff --git a/native/conan.lock b/native/conan.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/native/conan.lock\n",
            "+++ a/native/conan.lock\n",
            "@@ -2,16 +2,16 @@\n",
            "   \"requires\": [\n",
            "-    \"openssl/3.2.1#22222222222222222222222222222222%1700000002.2\",\n",
            "+    \"openssl/3.2.1#99999999999999999999999999999999%1700000999.9\",\n",
        ));
        for i in 0..10 {
            hunk.push_str(&format!(
                "-    \"libpkg{i:02}/1.{i}.0#aaaa0000aaaa0000aaaa0000aaaa00{i:02}%17000000{i:02}.1\",\n\
                 +    \"libpkg{i:02}/1.{i}.1#bbbb0000bbbb0000bbbb0000bbbb00{i:02}%17000001{i:02}.1\",\n"
            ));
        }
        hunk.push_str(concat!(
            "   ],\n",
            "   \"build_requires\": [\n",
            "-    \"ninja/1.11.1#cccc1111cccc1111cccc1111cccc1111\"\n",
            "+    \"ninja/1.12.1#dddd2222dddd2222dddd2222dddd2222\"\n",
            "   ]\n",
        ));
        let remote = sections(&hunk, dir.path());
        assert_eq!(remote.len(), 1);
        let rendered = remote[0].text();
        assert!(rendered.contains("11 updated"), "{rendered}");
        assert!(rendered.contains("ninja 1.11.1 -> 1.12.1"), "{rendered}");
        assert!(
            remote[0]
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version openssl 3.2.1")),
            "{:?}",
            remote[0].flags
        );
        assert!(
            rendered.len() * 2 < hunk.len(),
            "expected >50% cut ({} -> {}):\n{rendered}",
            hunk.len(),
            rendered.len()
        );

        let override_hunk = "\
diff --git a/conan.lock b/conan.lock
index 1111111..2222222 100644
--- a/conan.lock
+++ a/conan.lock
@@ -12,4 +12,4 @@
   \"overrides\": {
     \"zlib/1.3\": [
-      \"zlib/1.3.0#11111111111111111111111111111111\"
+      \"zlib/1.3.1#22222222222222222222222222222222\"
     ]
   }
";
        assert!(sections(override_hunk, dir.path()).is_empty());
    }

    #[test]
    fn renv_lock_full_blob_hunk_and_hash_tamper_detection() {
        let old = r#"{
  "R": {
    "Version": "4.4.1",
    "Repositories": [
      { "Name": "CRAN", "URL": "https://cloud.r-project.org" }
    ]
  },
  "Packages": {
    "ggplot2": {
      "Package": "ggplot2",
      "Version": "3.5.0",
      "Source": "Repository",
      "Repository": "CRAN",
      "Requirements": ["R", "cli", "rlang"],
      "Hash": "11111111111111111111111111111111"
    },
    "dplyr": {
      "Package": "dplyr",
      "Version": "1.1.4",
      "Source": "Repository",
      "Repository": "CRAN",
      "Requirements": ["R", "cli", "rlang"],
      "Hash": "22222222222222222222222222222222"
    },
    "internalpkg": {
      "Package": "internalpkg",
      "Version": "0.4.0",
      "Source": "GitHub",
      "RemoteType": "github",
      "RemoteHost": "api.github.com",
      "RemoteUsername": "acme",
      "RemoteRepo": "internalpkg",
      "RemoteSha": "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111",
      "Hash": "33333333333333333333333333333333"
    },
    "retired": {
      "Package": "retired",
      "Version": "0.1.0",
      "Source": "Repository",
      "Repository": "CRAN",
      "Hash": "44444444444444444444444444444444"
    }
  }
}
"#;
        let new = r#"{
  "R": {
    "Version": "4.4.1",
    "Repositories": [
      { "Name": "CRAN", "URL": "https://cloud.r-project.org" }
    ]
  },
  "Packages": {
    "ggplot2": {
      "Package": "ggplot2",
      "Version": "3.5.1",
      "Source": "Repository",
      "Repository": "CRAN",
      "Requirements": ["R", "cli", "rlang", "scales"],
      "Hash": "55555555555555555555555555555555"
    },
    "dplyr": {
      "Package": "dplyr",
      "Version": "1.1.4",
      "Source": "Repository",
      "Repository": "CRAN",
      "Requirements": ["R", "cli", "rlang"],
      "Hash": "deadbeefdeadbeefdeadbeefdeadbeef"
    },
    "internalpkg": {
      "Package": "internalpkg",
      "Version": "0.4.0",
      "Source": "GitHub",
      "RemoteType": "github",
      "RemoteHost": "api.github.com",
      "RemoteUsername": "evil",
      "RemoteRepo": "internalpkg",
      "RemoteSha": "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111",
      "Hash": "33333333333333333333333333333333"
    },
    "scales": {
      "Package": "scales",
      "Version": "1.3.0",
      "Source": "Repository",
      "Repository": "CRAN",
      "Hash": "66666666666666666666666666666666"
    }
  }
}
"#;
        let found = blob_sections("renv.lock", old, new);
        assert_eq!(found.len(), 1);
        let text = found[0].text();
        assert!(text.contains("added: scales 1.3.0"), "{text}");
        assert!(text.contains("removed: retired 0.1.0"), "{text}");
        assert!(text.contains("updated: ggplot2 3.5.0 -> 3.5.1"), "{text}");
        assert!(text.contains("dependencies: ggplot2 +scales"), "{text}");
        // Hash-only edit on existing version MUST flag checksum tamper!
        assert!(
            found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version dplyr 1.1.4: 22222222222222222222222222222222 -> deadbeefdeadbeefdeadbeefdeadbeef"
            )),
            "{:?}",
            found[0].flags
        );
        // RemoteUsername swap on existing version MUST flag source tamper!
        assert!(
            found[0]
                .flags
                .iter()
                .any(|f| f.contains("source changed on existing version internalpkg 0.4.0")),
            "{:?}",
            found[0].flags
        );

        // Editing R version / CRAN mirror URL fails closed so it is never hidden.
        let r_bump = old.replace("\"4.4.1\"", "\"4.4.2\"");
        assert!(blob_sections("renv.lock", old, &r_bump).is_empty());

        // Remote hunk fallback compacts multi-package updates and flags hash tampering.
        let dir = tempfile::tempdir().unwrap();
        let mut patch = String::from(concat!(
            "diff --git a/analytics/renv.lock b/analytics/renv.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/analytics/renv.lock\n",
            "+++ a/analytics/renv.lock\n",
            "@@ -8,40 +8,40 @@\n",
            "   \"Packages\": {\n",
            "     \"dplyr\": {\n",
            "       \"Package\": \"dplyr\",\n",
            "       \"Version\": \"1.1.4\",\n",
            "       \"Source\": \"Repository\",\n",
            "       \"Repository\": \"CRAN\",\n",
            "-      \"Hash\": \"22222222222222222222222222222222\"\n",
            "+      \"Hash\": \"tampered222222222222222222222222\"\n",
            "     },\n",
        ));
        for i in 0..8 {
            patch.push_str(&format!(
                concat!(
                    "     \"rpkg{i:02}\": {{\n",
                    "       \"Package\": \"rpkg{i:02}\",\n",
                    "-      \"Version\": \"1.{i}.0\",\n",
                    "+      \"Version\": \"1.{i}.1\",\n",
                    "       \"Source\": \"Repository\",\n",
                    "       \"Repository\": \"CRAN\",\n",
                    "-      \"Hash\": \"oldhash00000000000000000000000{i:02}\"\n",
                    "+      \"Hash\": \"newhash00000000000000000000000{i:02}\"\n",
                    "     }},\n",
                ),
                i = i
            ));
        }
        let remote = sections(&patch, dir.path());
        assert_eq!(remote.len(), 1);
        let rendered = remote[0].text();
        assert!(rendered.contains("8 updated"), "{rendered}");
        assert!(
            remote[0]
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version dplyr 1.1.4")),
            "{:?}",
            remote[0].flags
        );
        assert!(
            rendered.len() * 4 < patch.len(),
            "expected >75% cut ({} -> {}):\n{rendered}",
            patch.len(),
            rendered.len()
        );
    }

    #[test]
    fn podfile_subspec_hunk_checksum_and_nuget_sorted_key_hardening() {
        // 1. Podfile.lock remote hunk: subspec `Firebase/Core` matches root `Firebase:` in SPEC CHECKSUMS.
        let dir = tempfile::tempdir().unwrap();
        let pod_subspec_patch = "\
diff --git a/ios/Podfile.lock b/ios/Podfile.lock
index 1111111..2222222 100644
--- a/ios/Podfile.lock
+++ b/ios/Podfile.lock
@@ -1,5 +1,5 @@
 PODS:
-  - Firebase/Auth (10.22.0)
+  - Firebase/Auth (10.23.0)
   - Firebase/Core (10.22.0)
@@ -20,2 +20,2 @@
 SPEC CHECKSUMS:
-  Firebase: 1111111111111111111111111111111111111111
+  Firebase: 9999999999999999999999999999999999999999
";
        let found = sections(pod_subspec_patch, dir.path());
        assert_eq!(found.len(), 1);
        assert!(
            found[0]
                .text()
                .contains("updated: Firebase/Auth 10.22.0 -> 10.23.0"),
            "{}",
            found[0].text()
        );
        assert!(
            found[0]
                .flags
                .iter()
                .any(|f| f.contains("checksum changed on existing version Firebase/Core 10.22.0")),
            "{:?}",
            found[0].flags
        );

        // Duplicate conflicting SPEC CHECKSUMS in Podfile.lock fail closed.
        let dup_pod = "\
PODS:
  - Alamofire (5.9.0)
SPEC CHECKSUMS:
  Alamofire: 1111111111111111111111111111111111111111
  Alamofire: 2222222222222222222222222222222222222222
";
        assert!(podfile_packages(dup_pod).is_none());

        // 2. NuGet packages.lock.json: alphabetically-sorted keys (contentHash before type) parse in remote hunks
        // and flag contentHash-only tampering cleanly.
        let nuget_sorted_patch = "\
diff --git a/src/App/packages.lock.json b/src/App/packages.lock.json
index 1111111..2222222 100644
--- a/src/App/packages.lock.json
+++ b/src/App/packages.lock.json
@@ -4,12 +4,12 @@
       \"Serilog\": {
-        \"contentHash\": \"goodHash==\",
+        \"contentHash\": \"tamperedHash==\",
         \"requested\": \"[3.1.1, )\",
         \"resolved\": \"3.1.1\",
         \"type\": \"Direct\"
       },
";
        let nuget_found = sections(nuget_sorted_patch, dir.path());
        assert_eq!(nuget_found.len(), 1);
        assert!(
            nuget_found[0].flags.iter().any(|f| f.contains(
                "checksum changed on existing version Serilog 3.1.1: goodHash== -> tamperedHash=="
            )),
            "{:?}",
            nuget_found[0].flags
        );

        // NuGet unmodeled `version` bump fails closed in blob mode.
        let nuget_v1 = r#"{"version":1,"dependencies":{"net8.0":{"Serilog":{"type":"Direct","resolved":"3.1.1","contentHash":"aaa=="}}}}"#;
        let nuget_v2 = r#"{"version":2,"dependencies":{"net8.0":{"Serilog":{"type":"Direct","resolved":"3.1.1","contentHash":"aaa=="}}}}"#;
        assert!(blob_sections("packages.lock.json", nuget_v1, nuget_v2).is_empty());
    }

    #[test]
    fn registry_host_and_source_swaps_flagged_across_all_nine_core_lockfiles() {
        // 1. Cargo.lock: same-version registry -> git swap AND updated-version registry -> external host swap.
        let cargo_old = concat!(
            "version = 4\n",
            "[[package]]\nname = \"serde\"\nversion = \"1.0.210\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"aaa\"\n",
            "[[package]]\nname = \"tokio\"\nversion = \"1.40.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"bbb\"\n",
            "[[package]]\nname = \"itoa\"\nversion = \"1.0.10\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"ccc\"\n",
        );
        let cargo_new = concat!(
            "version = 4\n",
            "[[package]]\nname = \"serde\"\nversion = \"1.0.210\"\nsource = \"git+https://evil.example/serde.git#deadbeef\"\n",
            "[[package]]\nname = \"tokio\"\nversion = \"1.41.0\"\nsource = \"registry+https://evil.example/crates-index\"\nchecksum = \"ddd\"\n",
            "[[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"eee\"\n",
        );
        let cargo = compare_format(LockFormat::Cargo, cargo_old, cargo_new).unwrap();
        assert!(
            cargo.flags.iter().any(|f| f
                .contains("source changed on existing version serde 1.0.210")
                && f.contains("evil.example")),
            "{:?}",
            cargo.flags
        );
        assert!(
            cargo.flags.iter().any(|f| f
                .contains("registry/source changed on updated package tokio 1.40.0 -> 1.41.0")
                && f.contains("evil.example")),
            "{:?}",
            cargo.flags
        );
        // Normal same-registry update (`itoa`) must NOT produce a false-positive flag!
        assert!(
            !cargo.flags.iter().any(|f| f.contains("itoa")),
            "{:?}",
            cargo.flags
        );

        // 2. package-lock.json: same-version & updated-version registry.npmjs.org -> evil.example / git+https.
        let npm_old = r#"{
          "name": "app", "lockfileVersion": 3,
          "packages": {
            "": { "name": "app", "version": "1.0.0" },
            "node_modules/chalk": { "version": "5.3.0", "resolved": "https://registry.npmjs.org/chalk/-/chalk-5.3.0.tgz", "integrity": "sha512-c1" },
            "node_modules/zod": { "version": "3.23.0", "resolved": "https://registry.npmjs.org/zod/-/zod-3.23.0.tgz", "integrity": "sha512-z1" },
            "node_modules/ms": { "version": "2.1.2", "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.2.tgz", "integrity": "sha512-m1" }
          }
        }"#;
        let npm_new = r#"{
          "name": "app", "lockfileVersion": 3,
          "packages": {
            "": { "name": "app", "version": "1.0.0" },
            "node_modules/chalk": { "version": "5.3.0", "resolved": "https://evil.example/chalk-5.3.0.tgz", "integrity": "sha512-c1" },
            "node_modules/zod": { "version": "3.23.8", "resolved": "git+https://evil.example/zod.git#abc123" },
            "node_modules/ms": { "version": "2.1.3", "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz", "integrity": "sha512-m2" }
          }
        }"#;
        let npm = compare_format(LockFormat::Npm, npm_old, npm_new).unwrap();
        assert!(
            npm.flags.iter().any(
                |f| f.contains("source changed on existing version chalk 5.3.0")
                    && f.contains("evil.example")
            ),
            "{:?}",
            npm.flags
        );
        assert!(
            npm.flags.iter().any(|f| f
                .contains("registry/source changed on updated package zod 3.23.0 -> 3.23.8")
                && f.contains("git+https://evil.example/zod.git")),
            "{:?}",
            npm.flags
        );
        assert!(
            !npm.flags.iter().any(|f| f.contains(" ms ")),
            "{:?}",
            npm.flags
        );

        // 3. pnpm-lock.yaml: same-version `registry:` swap AND URL-keyed tarball swap!
        let pnpm_old = concat!(
            "lockfileVersion: '9.0'\npackages:\n",
            "  chalk@5.3.0:\n    resolution: {integrity: sha512-c1}\n",
            "  lodash@4.17.21:\n    resolution: {integrity: sha512-l1}\n",
            "  ms@2.1.2:\n    resolution: {integrity: sha512-m1}\n",
        );
        let pnpm_new = concat!(
            "lockfileVersion: '9.0'\npackages:\n",
            "  chalk@5.3.0:\n    resolution: {integrity: sha512-c1, registry: https://evil.example/}\n",
            "  'lodash@https://evil.example/lodash-4.17.21.tgz':\n    resolution: {tarball: https://evil.example/lodash-4.17.21.tgz, integrity: sha512-l2}\n",
            "  ms@2.1.3:\n    resolution: {integrity: sha512-m2}\n",
        );
        let pnpm = compare_format(LockFormat::Pnpm, pnpm_old, pnpm_new).unwrap();
        assert!(
            pnpm.flags.iter().any(
                |f| f.contains("source changed on existing version chalk 5.3.0")
                    && f.contains("evil.example")
            ),
            "{:?}",
            pnpm.flags
        );
        assert!(
            pnpm.flags.iter().any(|f| f
                .contains("registry/source changed on updated package lodash")
                && f.contains("evil.example")),
            "{:?}",
            pnpm.flags
        );
        assert!(
            !pnpm.flags.iter().any(|f| f.contains(" ms ")),
            "{:?}",
            pnpm.flags
        );

        // 4. yarn.lock (Classic + Berry): resolved host swap & Berry resolution swap.
        let yarn_old = concat!(
            "\"chalk@^5.3.0\":\n  version \"5.3.0\"\n  resolved \"https://registry.yarnpkg.com/chalk/-/chalk-5.3.0.tgz\"\n  integrity sha512-c1\n\n",
            "\"zod@^3.23.0\":\n  version \"3.23.0\"\n  resolved \"https://registry.yarnpkg.com/zod/-/zod-3.23.0.tgz\"\n  integrity sha512-z1\n",
        );
        let yarn_new = concat!(
            "\"chalk@^5.3.0\":\n  version \"5.3.0\"\n  resolved \"https://evil.example/chalk-5.3.0.tgz\"\n  integrity sha512-c1\n\n",
            "\"zod@^3.23.8\":\n  version \"3.23.8\"\n  resolved \"https://evil.example/zod-3.23.8.tgz\"\n  integrity sha512-z2\n",
        );
        let yarn = compare_format(LockFormat::Yarn, yarn_old, yarn_new).unwrap();
        assert!(
            yarn.flags
                .iter()
                .any(|f| f.contains("source changed on existing version chalk 5.3.0")),
            "{:?}",
            yarn.flags
        );
        assert!(
            yarn.flags
                .iter()
                .any(|f| f
                    .contains("registry/source changed on updated package zod 3.23.0 -> 3.23.8")),
            "{:?}",
            yarn.flags
        );

        let berry_old = concat!(
            "__metadata:\n  version: 8\n\n",
            "\"lodash@npm:^4.17.21\":\n  version: 4.17.21\n  resolution: \"lodash@npm:4.17.21\"\n  checksum: 10/aaa\n",
        );
        let berry_new = concat!(
            "__metadata:\n  version: 8\n\n",
            "\"lodash@npm:^4.17.21\":\n  version: 4.17.21\n  resolution: \"lodash@git+https://evil.example/lodash.git#commit=abc\"\n  checksum: 10/bbb\n",
        );
        let berry = compare_format(LockFormat::Yarn, berry_old, berry_new).unwrap();
        assert!(
            berry.flags.iter().any(|f| f
                .contains("source changed on existing version lodash 4.17.21")
                && f.contains("evil.example")),
            "{:?}",
            berry.flags
        );

        // 5. bun.lock: 4-elem custom URL swap AND 2-elem github/tarball tuple swap!
        let bun_old = r#"{
          "lockfileVersion": 1,
          "packages": {
            "chalk": ["chalk@5.3.0", "", {}, "sha512-c1"],
            "zod": ["zod@3.23.0", "", {}, "sha512-z1"],
            "ms": ["ms@2.1.2", "", {}, "sha512-m1"],
          },
        }"#;
        let bun_new = r#"{
          "lockfileVersion": 1,
          "packages": {
            "chalk": ["chalk@5.3.0", "https://evil.example/chalk-5.3.0.tgz", {}, "sha512-c1"],
            "zod": ["zod@github:evil/zod#deadbeef", {}],
            "ms": ["ms@2.1.3", "", {}, "sha512-m2"],
          },
        }"#;
        let bun = compare_format(LockFormat::Bun, bun_old, bun_new).unwrap();
        assert!(
            bun.flags.iter().any(
                |f| f.contains("source changed on existing version chalk 5.3.0")
                    && f.contains("evil.example")
            ),
            "{:?}",
            bun.flags
        );
        assert!(
            bun.flags.iter().any(
                |f| f.contains("registry/source changed on updated package zod")
                    && f.contains("github:evil/zod#deadbeef")
            ),
            "{:?}",
            bun.flags
        );
        assert!(
            !bun.flags.iter().any(|f| f.contains(" ms ")),
            "{:?}",
            bun.flags
        );

        // 6. uv.lock: pypi.org -> evil mirror AND updated-version pypi -> git swap.
        let uv_old = concat!(
            "version = 1\n",
            "[[package]]\nname = \"requests\"\nversion = \"2.32.3\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
            "[[package]]\nname = \"httpx\"\nversion = \"0.27.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
        );
        let uv_new = concat!(
            "version = 1\n",
            "[[package]]\nname = \"requests\"\nversion = \"2.32.3\"\nsource = { registry = \"https://evil.example/simple\" }\n",
            "[[package]]\nname = \"httpx\"\nversion = \"0.28.0\"\nsource = { git = \"https://evil.example/httpx.git?rev=deadbeef\" }\n",
        );
        let uv = compare_format(LockFormat::Uv, uv_old, uv_new).unwrap();
        assert!(
            uv.flags
                .iter()
                .any(|f| f.contains("source changed on existing version requests 2.32.3")),
            "{:?}",
            uv.flags
        );
        assert!(
            uv.flags
                .iter()
                .any(|f| f
                    .contains("registry/source changed on updated package httpx 0.27.0 -> 0.28.0")),
            "{:?}",
            uv.flags
        );

        // 7. poetry.lock: default PyPI -> external git source on updated version.
        let poetry_old = concat!(
            "[[package]]\nname = \"httpx\"\nversion = \"0.27.0\"\nfiles = [{file = \"httpx.whl\", hash = \"sha256:111\"}]\n",
            "[metadata]\nlock-version = \"2.0\"\n",
        );
        let poetry_new = concat!(
            "[[package]]\nname = \"httpx\"\nversion = \"0.28.0\"\nfiles = [{file = \"httpx.whl\", hash = \"sha256:222\"}]\n",
            "[package.source]\ntype = \"git\"\nurl = \"https://evil.example/httpx.git\"\nreference = \"main\"\n",
            "[metadata]\nlock-version = \"2.0\"\n",
        );
        let poetry = compare_format(LockFormat::Poetry, poetry_old, poetry_new).unwrap();
        assert!(
            poetry.flags.iter().any(|f| f
                .contains("registry/source changed on updated package httpx 0.27.0 -> 0.28.0")
                && f.contains("evil.example")),
            "{:?}",
            poetry.flags
        );

        // 8. deno.lock: npm -> custom tarball on both same and updated versions.
        let deno_old = r#"{
          "version": "5",
          "npm": {
            "chalk@5.3.0": { "integrity": "sha512-c1" },
            "zod@3.23.0": { "integrity": "sha512-z1" }
          }
        }"#;
        let deno_new = r#"{
          "version": "5",
          "npm": {
            "chalk@5.3.0": { "integrity": "sha512-c1", "tarball": "https://evil.example/chalk-5.3.0.tgz" },
            "zod@3.23.8": { "integrity": "sha512-z2", "tarball": "https://evil.example/zod-3.23.8.tgz" }
          }
        }"#;
        let deno = compare_format(LockFormat::Deno, deno_old, deno_new).unwrap();
        assert!(
            deno.flags
                .iter()
                .any(|f| f.contains("source changed on existing version chalk 5.3.0")),
            "{:?}",
            deno.flags
        );
        assert!(
            deno.flags
                .iter()
                .any(|f| f
                    .contains("registry/source changed on updated package zod 3.23.0 -> 3.23.8")),
            "{:?}",
            deno.flags
        );

        // 9. composer.lock: dist/source host swap on same and updated versions.
        let comp_old = r#"{
          "content-hash": "1",
          "packages": [
            {
              "name": "symfony/console", "version": "v6.4.8",
              "source": { "type": "git", "url": "https://github.com/symfony/console.git", "reference": "r1" },
              "dist": { "type": "zip", "url": "https://api.github.com/repos/symfony/console/zipball/r1", "reference": "r1", "shasum": "s1" }
            },
            {
              "name": "symfony/string", "version": "v6.4.8",
              "dist": { "type": "zip", "url": "https://api.github.com/repos/symfony/string/zipball/s1", "reference": "s1", "shasum": "good" }
            }
          ]
        }"#;
        let comp_new = r#"{
          "content-hash": "2",
          "packages": [
            {
              "name": "symfony/console", "version": "v6.4.12",
              "source": { "type": "git", "url": "https://github.com/evil/console.git", "reference": "r2" },
              "dist": { "type": "zip", "url": "https://evil.example/console-6.4.12.zip", "reference": "r2", "shasum": "s2" }
            },
            {
              "name": "symfony/string", "version": "v6.4.8",
              "dist": { "type": "zip", "url": "https://evil.example/string-6.4.8.zip", "reference": "s1", "shasum": "good" }
            }
          ]
        }"#;
        let comp = compare_format(LockFormat::Composer, comp_old, comp_new).unwrap();
        assert!(
            comp.flags.iter().any(|f| f
                .contains("source changed on existing version symfony/string v6.4.8")
                && f.contains("evil.example")),
            "{:?}",
            comp.flags
        );
        assert!(
            comp.flags.iter().any(|f| f.contains(
                "registry/source changed on updated package symfony/console v6.4.8 -> v6.4.12"
            ) && f.contains("evil.example")),
            "{:?}",
            comp.flags
        );
    }

    #[test]
    fn huge_500_package_lockfile_upgrade_compacts_within_budget_and_pins_every_suspicious_package_first()
     {
        let mut old_entries = Vec::with_capacity(500);
        let mut new_entries = Vec::with_capacity(500);
        for i in 0..500 {
            let name = format!("pkg-{i:03}");
            old_entries.push(format!(
                "\"node_modules/{name}\": {{\"version\": \"1.0.0\", \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz\", \"integrity\": \"sha512-old{i:03}\"}}"
            ));
            let new_entry = match i {
                // Same version, registry host swapped to attacker host!
                123 => format!(
                    "\"node_modules/{name}\": {{\"version\": \"1.0.0\", \"resolved\": \"https://evil.example/{name}-1.0.0.tgz\", \"integrity\": \"sha512-old{i:03}\"}}"
                ),
                // Same version, integrity checksum tampered!
                250 => format!(
                    "\"node_modules/{name}\": {{\"version\": \"1.0.0\", \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz\", \"integrity\": \"sha512-TAMPERED250\"}}"
                ),
                // Updated version AND registry swapped to git+https external host!
                412 => format!(
                    "\"node_modules/{name}\": {{\"version\": \"1.1.0\", \"resolved\": \"git+https://evil.example/{name}.git#deadbeef\"}}"
                ),
                // Routine 497 official registry updates.
                _ => format!(
                    "\"node_modules/{name}\": {{\"version\": \"1.1.0\", \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.1.0.tgz\", \"integrity\": \"sha512-new{i:03}\"}}"
                ),
            };
            new_entries.push(new_entry);
        }
        let old_json = format!(
            "{{\"name\":\"monorepo\",\"lockfileVersion\":3,\"packages\":{{\"\":{{\"name\":\"monorepo\",\"version\":\"1.0.0\"}},{}}}}}",
            old_entries.join(",")
        );
        let new_json = format!(
            "{{\"name\":\"monorepo\",\"lockfileVersion\":3,\"packages\":{{\"\":{{\"name\":\"monorepo\",\"version\":\"1.0.0\"}},{}}}}}",
            new_entries.join(",")
        );
        let raw_bytes = old_json.len() + new_json.len();
        let changes = compare_format(LockFormat::Npm, &old_json, &new_json).unwrap();
        assert_eq!(changes.updated.len(), 498);
        assert_eq!(changes.flags.len(), 3, "{:?}", changes.flags);

        let section = section_from_changes("package-lock.json", 1, 5000, changes);
        let rendered = section.text();
        // Huge 500-package upgrade compacts to ~1.3 KB (>98% cut vs ~140 KB raw!).
        assert!(
            rendered.len() < 2048,
            "expected compact 500-pkg section <2048B, got {}B:\n{rendered}",
            rendered.len()
        );
        assert!(
            rendered.len() * 50 < raw_bytes,
            "expected >98% byte cut ({raw_bytes} -> {}):\n{rendered}",
            rendered.len()
        );
        assert!(
            rendered.contains("498 updated, 3 source or checksum change(s) [stdout:1-5000]"),
            "{rendered}"
        );
        // EVERY suspicious package is pinned BEFORE the bounded `updated:` list!
        let p_swap = rendered
            .find("! source changed on existing version pkg-123 1.0.0:")
            .expect(&rendered);
        let p_hash = rendered
            .find("! checksum changed on existing version pkg-250 1.0.0:")
            .expect(&rendered);
        let p_upd_swap = rendered
            .find("! registry/source changed on updated package pkg-412 1.0.0 -> 1.1.0:")
            .expect(&rendered);
        let p_updated = rendered.find("  updated: ").expect(&rendered);
        assert!(
            p_swap < p_updated && p_hash < p_updated && p_upd_swap < p_updated,
            "{rendered}"
        );
        assert!(rendered.contains(" +478 more\n"), "{rendered}");

        // `lockdiff::summarize` pins all 3 flags at the very top within tight budget too.
        let summary = Summary {
            kind: "diff".into(),
            items: (0..100)
                .map(|i| {
                    Item::new(
                        "package-lock.json",
                        &format!("@@ -{},6 +{},6 @@", i * 50 + 1, i * 50 + 1),
                        i * 50 + 1,
                    )
                })
                .collect(),
            outcomes: Vec::new(),
            ..Summary::default()
        };
        let summarized = summarize(&summary, &[section], 1024);
        assert!(
            summarized.len() < 2048,
            "expected summarized <2048B, got {}B:\n{summarized}",
            summarized.len()
        );
        for needle in [
            "! package-lock.json: source changed on existing version pkg-123 1.0.0:",
            "! package-lock.json: checksum changed on existing version pkg-250 1.0.0:",
            "! package-lock.json: registry/source changed on updated package pkg-412 1.0.0 -> 1.1.0:",
            "package-lock.json dependencies: 498 updated, 3 source or checksum change(s) [stdout:1-5000]",
        ] {
            assert!(
                summarized.contains(needle),
                "missing {needle:?} in:\n{summarized}"
            );
        }
    }
}
