//! `justless move OLD NEW`: moves one file inside the workspace and rewrites the
//! imports that name it, as one change that lands whole or not at all.
//!
//! Planning only reads. It resolves both paths strictly inside the workspace,
//! snapshots a digest of the moved file and of every file it will edit, and
//! finds each import with the language's parser: Tree-sitter for JavaScript,
//! TypeScript, Python, Go, C/C++, Zig, Java, Kotlin, C#, Ruby, PHP, Elixir and
//! Swift, and syn for Rust. An edit replaces only the bytes of one specifier,
//! package name or path segment, never text in comments or strings. A specifier
//! is rewritten only when its new spelling resolves, after the move, to the file
//! it named before; anything else is listed for manual review.
//!
//! Applying takes the edit lock, checks every digest again, refuses an edit that
//! leaves a file unparseable, moves the file without replacing anything at the
//! destination and writes each edited file through a temporary file. A failure
//! at any step restores every written file, moves the file back and removes the
//! directories the move created.
//!
//! Rust modules are renamed only within their directory: `mod old;`, the paths
//! that name the module and the `use` items that import it are rewritten. A move
//! to another directory would change the module tree, so it is refused, unless
//! every declaration names the file with `#[path = "…"]`, whose literal is then
//! rewritten. Go imports name package directories: a move within a directory
//! changes no import, and a move of a package's only file to a new directory
//! rewrites the import paths. Other languages are moved without edits.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Value, json};

use justless_core::workspace::{Workspace, display_path, lock_state};
use justless_syntax::polyglot::Grammar;
use justless_syntax::syntax_check::{self, Change, Verdict};

pub fn command() -> Command<'static> {
    Command::new("move")
        .about("Move a file inside the workspace and rewrite the imports that name it")
        .arg(
            Arg::new("old")
                .required(true)
                .value_name("OLD")
                .help("The file to move"),
        )
        .arg(
            Arg::new("new")
                .required(true)
                .value_name("NEW")
                .help("Where to move it; must not exist"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .help("Preview the move and every import rewrite without changing any file"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print a machine-readable JSON plan or report"),
        )
}

pub fn run(workspace: &Workspace, sub: &ArgMatches, root_given: bool) -> Result<()> {
    let plan = plan_move(
        workspace,
        sub.value_of("old").unwrap_or_default(),
        sub.value_of("new").unwrap_or_default(),
        root_given,
    )?;
    let revisions = if sub.is_present("dry-run") {
        None
    } else {
        let revisions = apply_move(workspace, &plan)?;
        // Refresh the index so `query` finds the moved file's symbols at NEW.
        let _ = justless_graph::index::Index::open(workspace);
        Some(revisions)
    };
    if sub.is_present("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan_json(&plan, revisions.as_ref()))?
        );
    } else {
        print!("{}", render(&plan, revisions.as_ref()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// One replacement in one file: the bytes of an import specifier, a module name
/// or a path segment, and the text that replaces them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub bytes: Range<usize>,
    pub line: usize,
    pub old: String,
    pub new: String,
}

/// Every edit planned for one file, bound to the digest of the bytes it was
/// planned from.
#[derive(Clone, Debug)]
pub struct FileEdits {
    /// The file's path before the move. The moved file's is OLD.
    pub path: String,
    pub moved: bool,
    /// The text the edits were planned on, and its digest.
    original: String,
    digest: String,
    pub edits: Vec<Edit>,
}

/// An import or mention the move does not rewrite, for a person to check.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Review {
    pub file: String,
    pub line: usize,
    pub specifier: String,
    pub reason: String,
}

/// A read-only plan: the two paths, the edits and what needs manual review.
#[derive(Clone, Debug)]
pub struct MovePlan {
    pub old: String,
    pub new: String,
    /// The moved file's language, as reports name it.
    pub language: String,
    /// Whether imports of this language are rewritten at all.
    pub rewriting: bool,
    /// The moved file's bytes when planned, and their digest.
    old_bytes: Vec<u8>,
    old_digest: String,
    pub files: Vec<FileEdits>,
    pub review: Vec<Review>,
    pub notes: Vec<String>,
    /// Parent directories of NEW that do not exist yet, outermost first.
    pub created_dirs: Vec<String>,
}

impl MovePlan {
    pub fn total_edits(&self) -> usize {
        self.files.iter().map(|file| file.edits.len()).sum()
    }

    /// Where a planned file lives once the move is done.
    fn final_path<'a>(&'a self, file: &'a FileEdits) -> &'a str {
        if file.moved { &self.new } else { &file.path }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Script,
    Python,
    Rust,
    Go,
    C,
    Zig,
    Java,
    Kotlin,
    CSharp,
    Ruby,
    Php,
    Elixir,
    Swift,
    Other,
}

fn c_extra_header_kind(file: &str) -> Option<Option<Grammar>> {
    let ext = Path::new(file).extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("hh")
        || ext.eq_ignore_ascii_case("h++")
        || ext.eq_ignore_ascii_case("inl")
        || ext.eq_ignore_ascii_case("tpp")
        || ext.eq_ignore_ascii_case("ipp")
    {
        return Some(Some(Grammar::Cpp));
    }
    if ext.eq_ignore_ascii_case("inc") {
        return Some(None);
    }
    None
}

fn family(file: &str, text: Option<&str>) -> (Family, Option<Grammar>) {
    if Path::new(file).extension().is_some_and(|ext| ext == "rs") {
        return (Family::Rust, None);
    }
    let grammar = text
        .and_then(|text| Grammar::detect(file, text))
        .or_else(|| Grammar::for_file(file));
    if let Some(grammar) = grammar {
        let mapped = match grammar {
            Grammar::Java => Family::Java,
            Grammar::Kotlin => Family::Kotlin,
            Grammar::CSharp => Family::CSharp,
            Grammar::Ruby => Family::Ruby,
            Grammar::Php => Family::Php,
            Grammar::Elixir => Family::Elixir,
            Grammar::Swift => Family::Swift,
            other => match other.family() {
                Grammar::JavaScript => Family::Script,
                Grammar::Python => Family::Python,
                Grammar::Go => Family::Go,
                Grammar::C => Family::C,
                Grammar::Zig => Family::Zig,
                _ => Family::Other,
            },
        };
        return (mapped, Some(grammar));
    }
    if let Some(extra) = c_extra_header_kind(file) {
        return (Family::C, extra);
    }
    (Family::Other, None)
}

fn language_label(family: Family, grammar: Option<Grammar>) -> String {
    match (family, grammar) {
        (Family::Rust, _) => "Rust".into(),
        (Family::C, None) => "C/C++".into(),
        (_, Some(grammar)) => grammar.name().into(),
        (_, None) => "file".into(),
    }
}

use justless_core::text::{plural, source_digest as digest};

fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1
}

fn parent_dir(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn file_name(file: &str) -> &str {
    file.rsplit_once('/').map_or(file, |(_, name)| name)
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}

/// Plans moving `old_raw` to `new_raw`, reading files but writing none.
pub fn plan_move(
    workspace: &Workspace,
    old_raw: &str,
    new_raw: &str,
    root_given: bool,
) -> Result<MovePlan> {
    let (old, old_from_root) = resolve_old(workspace, old_raw, root_given)?;
    let new = resolve_new(workspace, new_raw, old_from_root)?;
    ensure!(
        old != new,
        "{old_raw} and {new_raw} name the same file ({old})"
    );
    let created_dirs = check_new(workspace, &new, new_raw)?;
    let old_bytes = justless_core::text::read_regular(&workspace.root.join(&old))
        .with_context(|| format!("read {old}"))?;
    let max_bytes = workspace.settings()?.max_file_bytes;
    let old_text = text_of(&old_bytes, max_bytes);
    let (old_family, old_grammar) = family(&old, old_text);
    let (new_family, new_grammar) = family(&new, old_text);
    ensure!(
        old_family == new_family,
        "{old} is a {} file and {new} would be read as {}; justless move keeps a file's language",
        language_label(old_family, old_grammar),
        language_label(new_family, new_grammar)
    );

    let mut skipped = BTreeMap::new();
    let listed = justless_graph::index::inputs(workspace, &mut skipped)?;
    let mut present = BTreeSet::new();
    let mut editable = BTreeSet::new();
    for file in listed {
        let Ok(meta) = fs::symlink_metadata(workspace.root.join(&file)) else {
            continue;
        };
        if meta.is_file() {
            editable.insert(file.clone());
        }
        if meta.is_file() || meta.file_type().is_symlink() {
            present.insert(file);
        }
    }
    present.insert(old.clone());
    editable.insert(old.clone());
    let mut after = present.clone();
    after.remove(&old);
    after.insert(new.clone());

    let mut planner = Planner {
        ws: workspace,
        old: old.clone(),
        new: new.clone(),
        max_bytes,
        before: present,
        after,
        editable,
        old_source: old_text.map(|text| Source {
            path: old.clone(),
            text: text.to_owned(),
            digest: digest(&old_bytes),
        }),
        files: BTreeMap::new(),
        review: Vec::new(),
        notes: Vec::new(),
        unread: RefCell::default(),
    };
    let label = language_label(old_family, old_grammar);
    let rewriting = match old_family {
        Family::Script => {
            planner.plan_scripts(true, &label);
            true
        }
        Family::Python => planner.plan_python(),
        Family::Rust => {
            planner.plan_rust()?;
            true
        }
        Family::Go => {
            planner.plan_go();
            true
        }
        Family::C => {
            planner.plan_c_family();
            true
        }
        Family::Zig => {
            planner.plan_zig();
            true
        }
        Family::Java => planner.plan_java(),
        Family::Kotlin => planner.plan_kotlin(),
        Family::CSharp => planner.plan_csharp(),
        Family::Ruby => planner.plan_ruby(),
        Family::Php => planner.plan_php(),
        Family::Elixir => planner.plan_elixir(),
        Family::Swift => planner.plan_swift(),
        Family::Other => {
            planner.notes.push(format!(
                "no import rewriting was attempted for {} files; the file is moved as is",
                if old_grammar.is_some() {
                    label.as_str()
                } else {
                    "these"
                }
            ));
            planner.plan_scripts(false, &label);
            false
        }
    };
    planner.plan_literal_paths();
    if old_text.is_none() && old_family != Family::Other {
        planner.notes.push(format!(
            "{old} is not UTF-8 text within max_file_bytes, so its own imports were not read"
        ));
    }
    let Planner {
        files,
        mut review,
        mut notes,
        unread,
        ..
    } = planner;
    let unread = unread.into_inner();
    if !unread.is_empty() {
        let shown: Vec<&str> = unread.iter().take(5).map(String::as_str).collect();
        let more = unread.len().saturating_sub(shown.len());
        notes.push(format!(
            "not checked, as larger than max_file_bytes or not UTF-8 text: {}{}",
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    let mut files: Vec<FileEdits> = files
        .into_values()
        .filter(|file| !file.edits.is_empty())
        .map(|mut file| {
            file.edits
                .sort_by_key(|edit| (edit.bytes.start, edit.bytes.end));
            file
        })
        .collect();
    // Listed, and written, in the order of their paths after the move.
    files.sort_by(|a, b| {
        let at = |file: &FileEdits| {
            if file.moved {
                new.clone()
            } else {
                file.path.clone()
            }
        };
        at(a).cmp(&at(b))
    });
    for file in &files {
        for pair in file.edits.windows(2) {
            ensure!(
                pair[0].bytes.end <= pair[1].bytes.start,
                "overlapping edits planned in {}; move refused",
                file.path
            );
        }
    }
    review.sort();
    review.dedup();
    Ok(MovePlan {
        old,
        new,
        language: label,
        rewriting,
        old_digest: digest(&old_bytes),
        old_bytes,
        files,
        review,
        notes,
        created_dirs,
    })
}

fn text_of(bytes: &[u8], max_bytes: u64) -> Option<&str> {
    if bytes.len() as u64 > max_bytes || bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `raw` as a workspace-relative path of normal components joined with `/`.
fn clean_relative(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in Path::new(raw).components() {
        match part {
            Component::Normal(name) => parts.push(name.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether `raw` ends the way a directory is named, in `/` or `/.`, which `mv`
/// never reads as a file.
fn names_directory(raw: &str) -> bool {
    let raw = raw
        .strip_suffix('.')
        .filter(|rest| rest.ends_with(std::path::is_separator))
        .unwrap_or(raw);
    raw.ends_with(std::path::is_separator)
}

fn is_bare(raw: &str) -> bool {
    !raw.is_empty()
        && Path::new(raw)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

/// Refuses a path with a `.git` or `.justless` component at any depth.
fn reject_reserved(relative: &str, raw: &str) -> Result<()> {
    if let Some(part) = relative
        .split('/')
        .find(|part| part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".justless"))
    {
        bail!("{raw} is inside {part}/, which justless move never changes");
    }
    Ok(())
}

/// OLD as a workspace-relative path, and whether a bare OLD was found from the
/// workspace root rather than from the current directory.
fn resolve_old(ws: &Workspace, raw: &str, root_given: bool) -> Result<(String, bool)> {
    ensure!(!raw.trim().is_empty(), "expected the file to move");
    ensure!(
        !names_directory(raw),
        "{raw} names a directory; justless move moves one file"
    );
    let resolved = crate::source::workspace_file(ws, raw, root_given)
        .with_context(|| format!("{raw} must be a workspace file reached without symlinks"))?;
    let relative =
        clean_relative(&resolved).with_context(|| format!("{raw} is outside the workspace"))?;
    reject_reserved(&relative, raw)?;
    let path = ws.root.join(&relative);
    // Walk every component so a symlinked parent or file is named as such.
    let mut current = ws.root.clone();
    for part in relative.split('/') {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "{raw}: {} is a symlink; justless move only moves real files through real directories",
                    current.strip_prefix(&ws.root).unwrap_or(&current).display()
                )
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                bail!("{raw} does not exist")
            }
            Err(error) => return Err(error).with_context(|| format!("inspect {raw}")),
        }
    }
    let meta = fs::symlink_metadata(&path).with_context(|| format!("inspect {raw}"))?;
    ensure!(
        !meta.is_dir(),
        "{raw} is a directory; justless move moves one file"
    );
    ensure!(meta.is_file(), "{raw} is not a regular file");
    ws.source_path(&relative)?;
    let from_root =
        is_bare(raw) && ws.cwd != ws.root && clean_relative(raw) == Some(relative.clone());
    Ok((relative, from_root))
}

/// NEW as a workspace-relative path. A bare NEW is read from where OLD was
/// found: the workspace root when a bare OLD resolved there, and otherwise the
/// current directory, like a shell path.
fn resolve_new(ws: &Workspace, raw: &str, old_from_root: bool) -> Result<String> {
    ensure!(!raw.trim().is_empty(), "expected the destination path");
    ensure!(
        !names_directory(raw),
        "{raw} names a directory; give the full destination file path"
    );
    let relative = if is_bare(raw) {
        if old_from_root || ws.cwd == ws.root {
            raw.to_owned()
        } else {
            let here = ws
                .cwd
                .strip_prefix(&ws.root)
                .ok()
                .and_then(Path::to_str)
                .unwrap_or_default();
            format!("{here}/{raw}")
        }
    } else {
        let joined = ws.cwd.join(raw);
        let lexical = crate::source::lexical_path(&joined);
        crate::source::reject_workspace_symlinks(&ws.root, &joined, &lexical, raw)
            .with_context(|| format!("{raw} must be a workspace path reached without symlinks"))?;
        // Resolve the deepest existing directory, such as macOS's /tmp, and
        // keep the rest, which the move creates.
        let mut existing = lexical.as_path();
        let mut rest = Vec::new();
        while fs::symlink_metadata(existing).is_err() {
            let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                break;
            };
            rest.push(name.to_owned());
            existing = parent;
        }
        let mut resolved =
            crate::source::canonicalize_clean(existing).unwrap_or_else(|_| existing.to_path_buf());
        // An existing NEW stays as written, so the existence check names it.
        if rest.is_empty() {
            resolved = lexical.clone();
            if let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name())
                && let Ok(parent) = crate::source::canonicalize_clean(parent)
            {
                resolved = parent.join(name);
            }
        }
        for name in rest.iter().rev() {
            resolved.push(name);
        }
        resolved
            .strip_prefix(&ws.root)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .with_context(|| format!("{raw} is outside the workspace"))?
    };
    let relative =
        clean_relative(&relative).with_context(|| format!("{raw} is outside the workspace"))?;
    reject_reserved(&relative, raw)?;
    Ok(relative)
}

/// Checks that NEW is free and that every existing parent is a real directory,
/// and returns the parents the move must create, outermost first.
fn check_new(ws: &Workspace, new: &str, raw: &str) -> Result<Vec<String>> {
    let parts = segments(new);
    let mut current = ws.root.clone();
    let mut missing = Vec::new();
    for (at, part) in parts.iter().enumerate() {
        current.push(part);
        let last = at + 1 == parts.len();
        let shown = parts[..=at].join("/");
        if !missing.is_empty() {
            if !last {
                missing.push(shown);
            }
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if last => {
                if meta.is_dir() {
                    bail!("{raw} is an existing directory; give the full destination file path");
                }
                bail!("{raw} already exists; justless move never replaces a file");
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "{raw}: {shown} is a symlink; justless move only moves files through real directories"
                )
            }
            Ok(meta) if !meta.is_dir() => bail!("{raw}: {shown} is not a directory"),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !last {
                    missing.push(shown);
                }
            }
            Err(error) => return Err(error).with_context(|| format!("inspect {shown}")),
        }
    }
    Ok(missing)
}

/// Rechecks OLD, as `resolve_old` did, before the move is applied.
fn check_old(ws: &Workspace, old: &str) -> Result<()> {
    let mut current = ws.root.clone();
    for part in segments(old) {
        current.push(part);
        let meta = fs::symlink_metadata(&current).with_context(|| {
            format!("{old} no longer exists; move aborted with 0 files changed")
        })?;
        ensure!(
            !meta.file_type().is_symlink(),
            "{old} now goes through a symlink; move aborted with 0 files changed"
        );
    }
    ensure!(
        fs::symlink_metadata(&current).is_ok_and(|meta| meta.is_file()),
        "{old} is no longer a regular file; move aborted with 0 files changed"
    );
    Ok(())
}

/// The relative path from directory `from` to `to`, with `/` separators: `.`
/// for the same directory and a `./` or `../` prefix otherwise.
fn relative_spec(from: &str, to: &str) -> String {
    let from = segments(from);
    let to = segments(to);
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let ups = from.len() - common;
    let rest = to[common..].join("/");
    match (ups, rest.is_empty()) {
        (0, true) => ".".into(),
        (0, false) => format!("./{rest}"),
        (_, true) => vec![".."; ups].join("/"),
        (_, false) => format!("{}{rest}", "../".repeat(ups)),
    }
}

/// `spec`, relative to directory `dir`, as a workspace-relative path, or `None`
/// when it climbs out of the workspace.
fn join_relative(dir: &str, spec: &str) -> Option<String> {
    let mut parts: Vec<&str> = segments(dir);
    for part in spec.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

// ---------------------------------------------------------------------------
// Planning state
// ---------------------------------------------------------------------------

/// A file's text and the digest of its bytes when it was read.
struct Source {
    path: String,
    text: String,
    digest: String,
}

struct Planner<'a> {
    ws: &'a Workspace,
    old: String,
    new: String,
    max_bytes: u64,
    /// Files that exist before the move, and after it.
    before: BTreeSet<String>,
    after: BTreeSet<String>,
    /// Regular files the move may edit.
    editable: BTreeSet<String>,
    old_source: Option<Source>,
    files: BTreeMap<String, FileEdits>,
    review: Vec<Review>,
    notes: Vec<String>,
    /// Files the planner wanted to read but could not: too large or not text.
    unread: RefCell<BTreeSet<String>>,
}

impl Planner<'_> {
    /// A file's text: a regular UTF-8 file within `max_file_bytes`.
    fn read(&self, file: &str) -> Option<Source> {
        let source = self.read_text(file);
        if source.is_none() && file != self.old {
            self.unread.borrow_mut().insert(file.to_owned());
        }
        source
    }

    fn read_text(&self, file: &str) -> Option<Source> {
        if file == self.old {
            return self.old_source.as_ref().map(|source| Source {
                path: source.path.clone(),
                text: source.text.clone(),
                digest: source.digest.clone(),
            });
        }
        let path = self.ws.root.join(file);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > self.max_bytes {
            return None;
        }
        let bytes = justless_core::text::read_regular(&path).ok()?;
        let text = text_of(&bytes, self.max_bytes)?.to_owned();
        Some(Source {
            path: file.to_owned(),
            digest: digest(&bytes),
            text,
        })
    }

    /// Where `file` lives after the move.
    fn located<'b>(&'b self, file: &'b str) -> &'b str {
        if file == self.old { &self.new } else { file }
    }

    /// The display name of `file` in edits and reviews: where it lives after the move.
    fn shown(&self, file: &str) -> String {
        self.located(file).to_owned()
    }

    fn edit(&mut self, source: &Source, bytes: Range<usize>, new: impl Into<String>) {
        let new = new.into();
        let old = source.text[bytes.clone()].to_owned();
        if old == new {
            return;
        }
        let moved = source.path == self.old;
        let entry = self
            .files
            .entry(source.path.clone())
            .or_insert_with(|| FileEdits {
                path: source.path.clone(),
                moved,
                original: source.text.clone(),
                digest: source.digest.clone(),
                edits: Vec::new(),
            });
        if entry.edits.iter().any(|edit| edit.bytes == bytes) {
            return;
        }
        entry.edits.push(Edit {
            line: line_of(&source.text, bytes.start),
            bytes,
            old,
            new,
        });
    }

    fn flag(&mut self, file: &str, line: usize, specifier: &str, reason: impl Into<String>) {
        self.review.push(Review {
            file: self.shown(file),
            line,
            specifier: specifier.to_owned(),
            reason: reason.into(),
        });
    }

    fn files_of(&self, wanted: Family) -> Vec<String> {
        self.editable
            .iter()
            .filter(|file| {
                if *file == &self.old {
                    let text = self.old_source.as_ref().map(|source| source.text.as_str());
                    family(file, text).0 == wanted
                } else {
                    family(file, None).0 == wanted
                }
            })
            .cloned()
            .collect()
    }
}

// ---------------------------------------------------------------------------
// JavaScript and TypeScript
// ---------------------------------------------------------------------------

/// Extensions tried, in order, after an extensionless specifier and after
/// `index` in a directory.
const SCRIPT_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "d.ts", "js", "jsx", "mts", "cts", "mjs", "cjs", "json",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptStyle {
    /// `./old.ts` names the file with its own extension.
    Exact,
    /// `./old` leaves the extension out.
    Extensionless,
    /// `./old.js` names `old.ts`, as TypeScript's ES module output does.
    Substituted,
    /// `./dir` names `dir/index.ts`.
    Directory,
}

/// A file's script extension, such as `ts` or `d.ts`, and the path before it.
fn script_extension(path: &str) -> Option<(&str, &str)> {
    let name = file_name(path);
    for compound in ["d.ts", "d.mts", "d.cts"] {
        if let Some(stem) = name.strip_suffix(compound)
            && let Some(stem) = stem.strip_suffix('.')
            && !stem.is_empty()
        {
            return Some((&path[..path.len() - compound.len() - 1], compound));
        }
    }
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| (&path[..path.len() - ext.len() - 1], ext))
}

/// The file a relative specifier names from directory `dir`, as Node and
/// TypeScript look it up, and how the specifier spells it.
fn resolve_script(
    files: &BTreeSet<String>,
    dir: &str,
    spec: &str,
) -> Option<(String, ScriptStyle)> {
    let directory_only = spec.len() > 1 && spec.ends_with('/');
    let joined = join_relative(dir, spec)?;
    if !directory_only && !joined.is_empty() {
        if files.contains(&joined) {
            return Some((joined, ScriptStyle::Exact));
        }
        for ext in SCRIPT_EXTENSIONS {
            let candidate = format!("{joined}.{ext}");
            if files.contains(&candidate) {
                return Some((candidate, ScriptStyle::Extensionless));
            }
        }
        if let Some((stem, ext)) = script_extension(&joined) {
            let substitutes: &[&str] = match ext {
                "js" => &["ts", "tsx", "d.ts"],
                "jsx" => &["tsx"],
                "mjs" => &["mts", "d.mts"],
                "cjs" => &["cts", "d.cts"],
                _ => &[],
            };
            for substitute in substitutes {
                let candidate = format!("{stem}.{substitute}");
                if files.contains(&candidate) {
                    return Some((candidate, ScriptStyle::Substituted));
                }
            }
        }
    }
    let prefix = if joined.is_empty() {
        String::new()
    } else {
        format!("{joined}/")
    };
    SCRIPT_EXTENSIONS.iter().find_map(|ext| {
        let candidate = format!("{prefix}index.{ext}");
        files
            .contains(&candidate)
            .then_some((candidate, ScriptStyle::Directory))
    })
}

/// A specifier from directory `dir` for `target`, spelled in `style` like
/// `original`.
fn script_specifier(dir: &str, target: &str, style: ScriptStyle, original: &str) -> String {
    let extensionless = |target: &str| match script_extension(target) {
        Some((stem, _)) => relative_spec(dir, stem),
        None => relative_spec(dir, target),
    };
    match style {
        ScriptStyle::Exact => relative_spec(dir, target),
        ScriptStyle::Extensionless => extensionless(target),
        ScriptStyle::Substituted => {
            let written = script_extension(original).map_or("js", |(_, ext)| ext);
            match script_extension(target) {
                Some((stem, ext)) => {
                    let ext = match ext {
                        "ts" | "d.ts" => "js",
                        "tsx" if written == "jsx" => "jsx",
                        "tsx" => "js",
                        "mts" | "d.mts" => "mjs",
                        "cts" | "d.cts" => "cjs",
                        other => other,
                    };
                    relative_spec(dir, &format!("{stem}.{ext}"))
                }
                None => relative_spec(dir, target),
            }
        }
        ScriptStyle::Directory => {
            let index =
                script_extension(file_name(target)).is_some_and(|(stem, _)| stem == "index");
            if index {
                let spec = relative_spec(dir, parent_dir(target));
                if original.len() > 1 && original.ends_with('/') {
                    format!("{spec}/")
                } else {
                    spec
                }
            } else {
                extensionless(target)
            }
        }
    }
}

fn is_relative_spec(spec: &str) -> bool {
    spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")
}

/// Splits a module specifier into its path part and optional `?query`/`#hash`
/// suffix, preserving a leading `#` (Node subpath imports such as `#utils/a`).
fn split_script_suffix(spec: &str) -> (&str, &str) {
    let q = spec.find('?');
    let h = spec.find('#').filter(|&at| at > 0);
    match (q, h) {
        (Some(a), Some(b)) => spec.split_at(a.min(b)),
        (Some(at), None) | (None, Some(at)) => spec.split_at(at),
        (None, None) => (spec, ""),
    }
}

/// Spells workspace-relative `target` in `style` like `original` (without any
/// leading `./`), for reverse-mapping through a `tsconfig.json` alias rule.
fn script_workspace_path(target: &str, style: ScriptStyle, original: &str) -> String {
    let extensionless = |target: &str| match script_extension(target) {
        Some((stem, _)) => stem.to_owned(),
        None => target.to_owned(),
    };
    match style {
        ScriptStyle::Exact => target.to_owned(),
        ScriptStyle::Extensionless => extensionless(target),
        ScriptStyle::Substituted => {
            let written = script_extension(original).map_or("js", |(_, ext)| ext);
            match script_extension(target) {
                Some((stem, ext)) => {
                    let ext = match ext {
                        "ts" | "d.ts" => "js",
                        "tsx" if written == "jsx" => "jsx",
                        "tsx" => "js",
                        "mts" | "d.mts" => "mjs",
                        "cts" | "d.cts" => "cjs",
                        other => other,
                    };
                    format!("{stem}.{ext}")
                }
                None => target.to_owned(),
            }
        }
        ScriptStyle::Directory => {
            let index =
                script_extension(file_name(target)).is_some_and(|(stem, _)| stem == "index");
            if index {
                let dir = parent_dir(target);
                if original.len() > 1 && original.ends_with('/') {
                    format!("{dir}/")
                } else {
                    dir.to_owned()
                }
            } else {
                extensionless(target)
            }
        }
    }
}

/// One static module specifier: the bytes between its quotes and their text.
struct ScriptSpec {
    content: Range<usize>,
    value: String,
    escaped: bool,
    /// An `import`, `export … from`, `require()` or `import()`, rather than a
    /// string passed to a call such as `jest.mock()` or `require.resolve()`.
    load: bool,
}

/// Methods whose first argument names a module the way an import does, such
/// as `jest.mock()`, `vi.importActual()` and `require.resolve()`.
const SCRIPT_MENTIONS: &[&str] = &[
    "mock",
    "doMock",
    "unmock",
    "dontMock",
    "setMock",
    "requireActual",
    "requireMock",
    "importActual",
    "importMock",
    "resolve",
];

fn parse_tree(grammar: Grammar, text: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    let language = grammar.language()?;
    parser.set_language(&language).ok()?;
    parser.parse(text, None)
}

/// Visits every node of `tree` in document order; `visit` returns whether to
/// go on into the node's children.
fn walk_tree<'t>(
    tree: &'t tree_sitter::Tree,
    mut visit: impl FnMut(tree_sitter::Node<'t>) -> bool,
) {
    let mut cursor = tree.walk();
    loop {
        if visit(cursor.node()) && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn node_text<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> &'a str {
    text.get(node.byte_range()).unwrap_or_default()
}

/// The specifier in a `string` or substitution-free `template_string` node.
fn string_spec(node: tree_sitter::Node<'_>, text: &str) -> Option<ScriptSpec> {
    if !matches!(node.kind(), "string" | "template_string") {
        return None;
    }
    let range = node.byte_range();
    if range.len() < 2 {
        return None;
    }
    let mut cursor = node.walk();
    let mut escaped = false;
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "template_substitution" => return None,
            "escape_sequence" => escaped = true,
            _ => {}
        }
    }
    let content = range.start + 1..range.end - 1;
    Some(ScriptSpec {
        value: text.get(content.clone())?.to_owned(),
        content,
        escaped,
        load: true,
    })
}

/// Every static specifier of an `import`, `export … from`, `require()` or
/// `import()` in a script, found with its grammar, and the strings passed to
/// `jest.mock()`-style calls.
/// One dynamic template-literal module specifier (contains `${...}`).
struct DynamicScriptSpec {
    start: usize,
    raw: String,
    fragments: Vec<String>,
}

/// Extracts static text fragments from a `template_string` that contains at
/// least one `template_substitution`, returning `None` for static templates.
fn dynamic_template_spec(node: tree_sitter::Node<'_>, text: &str) -> Option<DynamicScriptSpec> {
    if node.kind() != "template_string" {
        return None;
    }
    let range = node.byte_range();
    if range.len() < 2 {
        return None;
    }
    let inner_start = range.start + 1;
    let inner_end = range.end - 1;
    let mut cursor = node.walk();
    let mut subs: Vec<Range<usize>> = Vec::new();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "template_substitution" {
            subs.push(child.byte_range());
        }
    }
    if subs.is_empty() {
        return None;
    }
    subs.sort_by_key(|r| r.start);
    let mut fragments = Vec::with_capacity(subs.len() + 1);
    let mut pos = inner_start;
    for sub in subs {
        fragments.push(text.get(pos..sub.start)?.to_owned());
        pos = sub.end;
    }
    fragments.push(text.get(pos..inner_end)?.to_owned());
    Some(DynamicScriptSpec {
        start: inner_start,
        raw: text.get(range)?.to_owned(),
        fragments,
    })
}

fn script_tree(grammar: Grammar, text: &str) -> Option<(Cow<'_, str>, tree_sitter::Tree)> {
    let (language, parsed): (Grammar, Cow<'_, str>) = match grammar {
        Grammar::Vue | Grammar::Svelte | Grammar::Astro => {
            let (blanked, jsx) =
                justless_core::components::scripts(text, grammar == Grammar::Astro);
            let language = if jsx {
                Grammar::Tsx
            } else {
                Grammar::TypeScript
            };
            (language, Cow::Owned(blanked))
        }
        other => (other, Cow::Borrowed(text)),
    };
    let tree = parse_tree(language, &parsed)?;
    Some((parsed, tree))
}

fn script_specifiers(grammar: Grammar, text: &str) -> Vec<ScriptSpec> {
    let Some((parsed, tree)) = script_tree(grammar, text) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    walk_tree(&tree, |node| {
        let mut load = true;
        let source = match node.kind() {
            "import_statement" => node.child_by_field_name("source").or_else(|| {
                let mut cursor = node.walk();
                node.named_children(&mut cursor)
                    .find(|child| child.kind() == "import_require_clause")
                    .and_then(|clause| clause.child_by_field_name("source"))
            }),
            "export_statement" => node.child_by_field_name("source"),
            "import_type" => node.child_by_field_name("source").or_else(|| {
                let mut cursor = node.walk();
                node.named_children(&mut cursor)
                    .find(|child| matches!(child.kind(), "string" | "template_string"))
            }),
            "call_expression" => node.child_by_field_name("function").and_then(|function| {
                let loads = function.kind() == "import"
                    || (function.kind() == "identifier"
                        && node_text(function, &parsed) == "require");
                load = loads;
                let mentions = function.kind() == "member_expression"
                    && function
                        .child_by_field_name("property")
                        .is_some_and(|property| {
                            SCRIPT_MENTIONS.contains(&node_text(property, &parsed))
                        });
                (loads || mentions)
                    .then(|| node.child_by_field_name("arguments")?.named_child(0))
                    .flatten()
            }),
            // `new URL('./x', import.meta.url)` resolves from the module too.
            "new_expression" => {
                load = false;
                let arguments = node.child_by_field_name("arguments");
                let url = node
                    .child_by_field_name("constructor")
                    .is_some_and(|constructor| node_text(constructor, &parsed) == "URL")
                    && arguments
                        .and_then(|arguments| arguments.named_child(1))
                        .is_some_and(|base| node_text(base, &parsed) == "import.meta.url");
                url.then(|| arguments?.named_child(0)).flatten()
            }
            _ => None,
        };
        if let Some(mut spec) = source.and_then(|source| string_spec(source, text)) {
            spec.load = load;
            specs.push(spec);
        }
        true
    });
    specs
}

/// Template-literal dynamic specifiers in `import(...)`, `require(...)` and
/// `jest.mock(...)`-style calls that contain `${...}` substitutions.
fn dynamic_script_specifiers(grammar: Grammar, text: &str) -> Vec<DynamicScriptSpec> {
    if !text.contains("${") {
        return Vec::new();
    }
    let Some((parsed, tree)) = script_tree(grammar, text) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    walk_tree(&tree, |node| {
        let source = match node.kind() {
            "call_expression" => node.child_by_field_name("function").and_then(|function| {
                let loads = function.kind() == "import"
                    || (function.kind() == "identifier"
                        && node_text(function, &parsed) == "require");
                let mentions = function.kind() == "member_expression"
                    && function
                        .child_by_field_name("property")
                        .is_some_and(|property| {
                            SCRIPT_MENTIONS.contains(&node_text(property, &parsed))
                        });
                (loads || mentions)
                    .then(|| node.child_by_field_name("arguments")?.named_child(0))
                    .flatten()
            }),
            _ => None,
        };
        if let Some(spec) = source.and_then(|source| dynamic_template_spec(source, text)) {
            specs.push(spec);
        }
        true
    });
    specs
}

fn dynamic_suffix_compatible(target: &str, suffix: &str) -> bool {
    let (suffix, _) = split_script_suffix(suffix);
    if suffix.is_empty() {
        return true;
    }
    let target_stem = script_extension(target).map_or(target, |(stem, _)| stem);
    let target_ext = script_extension(target).map(|(_, ext)| ext);
    let ext_compatible = |written: &str| -> bool {
        let Some(actual) = target_ext else {
            return false;
        };
        if actual == written {
            return true;
        }
        matches!(
            (written, actual),
            ("js", "ts" | "tsx" | "d.ts")
                | ("jsx", "tsx")
                | ("mjs", "mts" | "d.mts")
                | ("cjs", "cts" | "d.cts")
        )
    };
    if let Some(dot_ext) = suffix.strip_prefix('.')
        && !dot_ext.contains('/')
    {
        return ext_compatible(dot_ext);
    }
    if target.ends_with(suffix) || target_stem.ends_with(suffix) {
        return true;
    }
    if let Some((suf_stem, suf_ext)) = script_extension(suffix)
        && ext_compatible(suf_ext)
        && target_stem.ends_with(suf_stem)
    {
        return true;
    }
    // Directory barrel match when suffix is a directory segment like `/dir` or `/dir/`.
    let trimmed = suffix.trim_end_matches('/');
    if !trimmed.is_empty()
        && let Some(dir_target) = target_stem.strip_suffix("/index")
        && dir_target.ends_with(trimmed)
    {
        return true;
    }
    false
}

fn dynamic_template_matches_target(
    file_dir: &str,
    target: &str,
    fragments: &[String],
    config: Option<&crate::source::JsTsConfig>,
) -> bool {
    let Some((prefix, rest)) = fragments.split_first() else {
        return false;
    };
    let suffix = rest.last().map(String::as_str).unwrap_or("");
    if !dynamic_suffix_compatible(target, suffix) {
        return false;
    }
    let target_stem = script_extension(target).map_or(target, |(stem, _)| stem);
    let middle = if rest.len() > 1 {
        &rest[..rest.len() - 1]
    } else {
        &[]
    };
    if !middle.iter().all(|part| {
        part.is_empty() || target.contains(part.as_str()) || target_stem.contains(part.as_str())
    }) {
        return false;
    }
    if prefix.starts_with("./") || prefix.starts_with("../") {
        let (dir_part, name_prefix) = match prefix.rfind('/') {
            Some(at) => (&prefix[..=at], &prefix[at + 1..]),
            None => (prefix.as_str(), ""),
        };
        let Some(base_dir) = join_relative(file_dir, dir_part) else {
            return false;
        };
        let remainder = if base_dir.is_empty() {
            target
        } else if let Some(r) = target
            .strip_prefix(base_dir.as_str())
            .and_then(|r| r.strip_prefix('/'))
        {
            r
        } else {
            return false;
        };
        return name_prefix.is_empty() || remainder.starts_with(name_prefix);
    }
    if prefix.is_empty() {
        let old_name = file_name(target_stem);
        let suffix_has_ident = !suffix.is_empty()
            && !suffix.starts_with('.')
            && ((old_name != "index" && suffix.contains(old_name))
                || suffix.contains('/') && dynamic_suffix_compatible(target, suffix));
        let middle_has_ident = old_name != "index"
            && middle
                .iter()
                .any(|part| !part.is_empty() && part.contains(old_name));
        return suffix_has_ident || middle_has_ident;
    }
    if config.is_some_and(|cfg| cfg.alias_prefix_could_match(prefix, target)) {
        return true;
    }
    if let Some(aliased) = prefix
        .strip_prefix("@/")
        .or_else(|| prefix.strip_prefix("~/"))
        .or_else(|| prefix.strip_prefix("#/"))
    {
        if aliased.is_empty() {
            // e.g. `@/${dir}/old` — require a static path/stem fragment beyond just an extension.
            let old_name = file_name(target_stem);
            return (!suffix.is_empty()
                && !suffix.starts_with('.')
                && ((old_name != "index" && suffix.contains(old_name)) || suffix.contains('/')))
                || (old_name != "index" && middle.iter().any(|p| p.contains(old_name)));
        }
        let clean = aliased.trim_start_matches('/');
        if target.starts_with(clean)
            || target.contains(&format!("/{clean}"))
            || target_stem.starts_with(clean)
            || target_stem.contains(&format!("/{clean}"))
        {
            return true;
        }
    }
    false
}

/// Whether a script may name `file` in a relative specifier: by its stem, or by
/// its directory when it is an `index` file.
fn may_name(text: &str, file: &str) -> bool {
    let stem = script_extension(file).map_or(file, |(stem, _)| stem);
    let name = file_name(stem);
    if name == "index" {
        return true;
    }
    text.contains(name)
}

impl Planner<'_> {
    /// Rewrites relative specifiers that name OLD in every script, and the
    /// moved script's own relative specifiers. Without `rewrite`, imports of
    /// OLD are only listed for review.
    fn plan_scripts(&mut self, rewrite: bool, label: &str) {
        let config = crate::source::load_js_ts_config(self.ws);
        for file in self.files_of(Family::Script) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            // A file that spells neither name imports neither file, unless a
            // tsconfig alias names the file exactly or a template-literal
            // dynamic import may construct a path to it.
            if file != self.old
                && config.is_none()
                && !may_name(&source.text, &self.old)
                && !may_name(&source.text, &self.new)
                && !source.text.contains("${")
            {
                continue;
            }
            let Some(grammar) = Grammar::detect(&file, &source.text) else {
                continue;
            };
            if grammar.family() != Grammar::JavaScript {
                continue;
            }
            for spec in script_specifiers(grammar, &source.text) {
                let line = line_of(&source.text, spec.content.start);
                if !spec.load {
                    self.plan_script_mention(&file, &spec, line, config.as_ref());
                    continue;
                }
                if is_relative_spec(&spec.value) {
                    self.plan_script_spec(&source, &spec, line, rewrite, label);
                } else {
                    self.plan_script_alias(&source, &spec, line, rewrite, label, config.as_ref());
                }
            }
            self.plan_script_dynamic(&source, grammar, config.as_ref());
        }
    }

    /// Rewrites a non-relative specifier when `tsconfig.json` / `jsconfig.json`
    /// resolves it uniquely via a single-target wildcard `paths` rule or
    /// `baseUrl`, the same rule uniquely expresses `self.new`, and the rewritten
    /// specifier round-trip resolves to `self.new` in `self.after`. Fixed,
    /// multi-target, ambiguous, or unconfigured aliases stay in manual review.
    fn plan_script_alias(
        &mut self,
        source: &Source,
        spec: &ScriptSpec,
        line: usize,
        rewrite: bool,
        label: &str,
        config: Option<&crate::source::JsTsConfig>,
    ) {
        let file = source.path.as_str();
        let (path_part, suffix) = split_script_suffix(&spec.value);
        if let Some(cfg) = config {
            match cfg.resolve_alias_with(path_part, |expanded| {
                resolve_script(&self.before, "", expanded)
            }) {
                crate::source::JsAliasResolution::Unique {
                    rule,
                    value: (target, style),
                } => {
                    if target != self.old {
                        return;
                    }
                    if !rewrite {
                        self.flag(
                            file,
                            line,
                            &spec.value,
                            format!(
                                "imports the moved file via alias; imports of {label} files are not rewritten"
                            ),
                        );
                        return;
                    }
                    let spelled = script_workspace_path(&self.new, style, path_part);
                    let candidate = rule.express(&spelled);
                    let verified = candidate.as_deref().is_some_and(|rewritten_path| {
                        matches!(
                            cfg.resolve_alias_with(rewritten_path, |expanded| {
                                resolve_script(&self.after, "", expanded)
                            }),
                            crate::source::JsAliasResolution::Unique {
                                rule: after_rule,
                                value: (resolved, _),
                            } if after_rule == rule && resolved == self.new
                        )
                    });
                    if let Some(rewritten_path) = candidate
                        && verified
                    {
                        let rewritten = format!("{rewritten_path}{suffix}");
                        let printable = !rewritten.contains(['\'', '"', '`', '\\', '\n', '\r'])
                            && !rewritten.contains("${");
                        if !spec.escaped && printable {
                            self.edit(source, spec.content.clone(), rewritten);
                            return;
                        }
                    }
                    self.flag(
                        file,
                        line,
                        &spec.value,
                        "configured path alias or baseUrl resolves to the moved file, but cannot be uniquely rewritten to the destination; not rewritten",
                    );
                    return;
                }
                crate::source::JsAliasResolution::AmbiguousOrFixed => {
                    if crate::source::js_alias_matches(file, path_part, &self.old, Some(cfg)) {
                        self.flag(
                            file,
                            line,
                            &spec.value,
                            "non-relative specifier (fixed, multi-target or ambiguous path alias) resolves to the moved file; not rewritten",
                        );
                    }
                    return;
                }
                crate::source::JsAliasResolution::NoMatch => {}
            }
        }
        if file != self.old && crate::source::js_alias_matches(file, path_part, &self.old, config) {
            self.flag(
                file,
                line,
                &spec.value,
                "non-relative specifier (path alias, baseUrl or package name) resolves to the moved file; not rewritten",
            );
        }
    }

    /// A path passed to `jest.mock()`, `require.resolve()` or `new URL()`: listed
    /// when it names the moved file, or when the moved file's own path stops
    /// resolving.
    fn plan_script_mention(
        &mut self,
        file: &str,
        spec: &ScriptSpec,
        line: usize,
        config: Option<&crate::source::JsTsConfig>,
    ) {
        let (path_part, _) = split_script_suffix(&spec.value);
        if !is_relative_spec(&spec.value) {
            if file != self.old
                && crate::source::js_alias_matches(file, path_part, &self.old, config)
            {
                self.flag(
                    file,
                    line,
                    &spec.value,
                    "names the moved file via alias in a mock, resolve or URL call; not rewritten",
                );
            }
            return;
        }
        let before = resolve_script(&self.before, parent_dir(file), path_part);
        if before
            .as_ref()
            .is_some_and(|(target, _)| *target == self.old)
        {
            self.flag(
                file,
                line,
                &spec.value,
                "names the moved file in a mock, resolve or URL call; not rewritten",
            );
        } else if file == self.old
            && let Some((target, _)) = before
            && resolve_script(&self.after, parent_dir(&self.new), path_part)
                .is_none_or(|(found, _)| found != target)
        {
            let reason = format!(
                "names {target} relative to the moved file, which no longer reaches it; not rewritten"
            );
            self.flag(file, line, &spec.value, reason);
        }
    }

    /// Lists template-literal dynamic imports (`import(\`...\${x}...\`)`,
    /// `require(\`...\${x}...\`)`) that may reference the moved file or resolve
    /// relative to the moved file's changed directory.
    fn plan_script_dynamic(
        &mut self,
        source: &Source,
        grammar: Grammar,
        config: Option<&crate::source::JsTsConfig>,
    ) {
        let file = source.path.as_str();
        let file_dir = parent_dir(file);
        let moved_dir_changed = file == self.old && parent_dir(&self.old) != parent_dir(&self.new);
        for spec in dynamic_script_specifiers(grammar, &source.text) {
            let line = line_of(&source.text, spec.start);
            let starts_relative = spec
                .fragments
                .first()
                .is_some_and(|p| p.starts_with("./") || p.starts_with("../"));
            if moved_dir_changed && starts_relative {
                self.flag(
                    file,
                    line,
                    &spec.raw,
                    "dynamic template-literal import in the moved file resolves relative to its directory; not rewritten",
                );
                continue;
            }
            if dynamic_template_matches_target(file_dir, &self.old, &spec.fragments, config) {
                self.flag(
                    file,
                    line,
                    &spec.raw,
                    "dynamic template-literal import may reference the moved file; not rewritten",
                );
            }
        }
    }

    fn plan_script_spec(
        &mut self,
        source: &Source,
        spec: &ScriptSpec,
        line: usize,
        rewrite: bool,
        label: &str,
    ) {
        let file = source.path.as_str();
        // A query or hash suffix, as bundlers allow, is kept as written.
        let (path_part, suffix) = split_script_suffix(&spec.value);
        let before_dir = parent_dir(file).to_owned();
        let after_dir = parent_dir(self.located(file)).to_owned();
        let before = resolve_script(&self.before, &before_dir, path_part);
        let after = resolve_script(&self.after, &after_dir, path_part).map(|(target, _)| target);
        let Some((target, style)) = before else {
            if after.as_deref() == Some(self.new.as_str()) {
                let reason = format!(
                    "after the move this specifier resolves to {}; check it",
                    self.new
                );
                self.flag(file, line, &spec.value, reason);
            } else if file == self.old && before_dir != after_dir && after.is_none() {
                self.flag(
                    file,
                    line,
                    &spec.value,
                    "relative specifier in the moved file names no workspace file; not rewritten",
                );
            }
            return;
        };
        let names_old = target == self.old;
        let desired = if names_old {
            self.new.clone()
        } else {
            target.clone()
        };
        if after.as_deref() == Some(desired.as_str()) {
            return;
        }
        if !names_old && file != self.old {
            let reason = format!(
                "after the move this specifier resolves to {} instead of {target}; not rewritten",
                after.as_deref().unwrap_or("no file")
            );
            self.flag(file, line, &spec.value, reason);
            return;
        }
        if !rewrite {
            self.flag(
                file,
                line,
                &spec.value,
                format!("imports the moved file; imports of {label} files are not rewritten"),
            );
            return;
        }
        let rewritten = format!(
            "{}{suffix}",
            script_specifier(&after_dir, &desired, style, path_part)
        );
        let resolves = resolve_script(
            &self.after,
            &after_dir,
            &rewritten[..rewritten.len() - suffix.len()],
        )
        .is_some_and(|(found, _)| found == desired);
        let printable =
            !rewritten.contains(['\'', '"', '`', '\\', '\n', '\r']) && !rewritten.contains("${");
        if spec.escaped || !resolves || !printable {
            let reason = format!(
                "no relative specifier written like this one resolves to {desired} after the move; not rewritten"
            );
            self.flag(file, line, &spec.value, reason);
            return;
        }
        self.edit(source, spec.content.clone(), rewritten);
    }
}

// ---------------------------------------------------------------------------
// Python
// ---------------------------------------------------------------------------

/// Directories a `src` layout imports from, when they are not packages.
const PY_SOURCE_ROOTS: &[&str] = &["src", "lib", "python"];

/// What a Python module path names: a module file, a regular package (its
/// `__init__.py` and directory) or a namespace package (a directory alone).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PyHit {
    file: Option<String>,
    dir: Option<String>,
}

/// A module as an import spells it: leading dots and the dotted name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PyModule {
    dots: usize,
    dotted: String,
}

fn has_dir(files: &BTreeSet<String>, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let prefix = format!("{dir}/");
    files
        .range(prefix.clone()..)
        .next()
        .is_some_and(|file| file.starts_with(&prefix))
}

fn join_dir(base: &str, rest: &str) -> String {
    match (base.is_empty(), rest.is_empty()) {
        (true, _) => rest.to_owned(),
        (false, true) => base.to_owned(),
        (false, false) => format!("{base}/{rest}"),
    }
}

/// The module `parts` names under directory `base`, as Python's path finder
/// looks for it: a package, then a module file, then a namespace directory.
fn py_lookup(files: &BTreeSet<String>, base: &str, parts: &[&str]) -> Option<PyHit> {
    // Every intermediate segment must resolve as a package (regular or
    // namespace), not be shadowed by a plain module file (`sub.py`).
    for depth in 1..parts.len() {
        let prefix = join_dir(base, &parts[..depth].join("/"));
        let is_pkg = files.contains(&join_dir(&prefix, "__init__.py"))
            || files.contains(&join_dir(&prefix, "__init__.pyi"));
        if !is_pkg
            && (files.contains(&format!("{prefix}.py")) || files.contains(&format!("{prefix}.pyi")))
        {
            return None;
        }
    }
    let path = join_dir(base, &parts.join("/"));
    for init in ["__init__.py", "__init__.pyi"] {
        let file = join_dir(&path, init);
        if files.contains(&file) {
            return Some(PyHit {
                file: Some(file),
                dir: Some(path),
            });
        }
    }
    if !parts.is_empty() {
        for ext in ["py", "pyi"] {
            let file = format!("{path}.{ext}");
            if files.contains(&file) {
                return Some(PyHit {
                    file: Some(file),
                    dir: None,
                });
            }
        }
    }
    has_dir(files, &path).then_some(PyHit {
        file: None,
        dir: Some(path),
    })
}

fn py_identifier(name: &str) -> bool {
    const KEYWORDS: &str = "False None True and as assert async await break class continue def \
        del elif else except finally for from global if import in is lambda nonlocal not or pass \
        raise return try while with yield";
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
        && !KEYWORDS
            .split_ascii_whitespace()
            .any(|keyword| keyword == name)
}

/// A dotted name's identifiers joined with dots, when the node holds nothing
/// else but whitespace.
fn py_dotted(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    if node.kind() != "dotted_name" {
        return None;
    }
    let mut cursor = node.walk();
    let parts: Vec<&str> = node
        .named_children(&mut cursor)
        .map(|child| (child.kind() == "identifier").then(|| node_text(child, text)))
        .collect::<Option<_>>()?;
    let dotted = parts.join(".");
    let written: String = node_text(node, text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    (written == dotted && !dotted.is_empty()).then_some(dotted)
}

fn py_module(node: tree_sitter::Node<'_>, text: &str) -> Option<PyModule> {
    match node.kind() {
        "dotted_name" => Some(PyModule {
            dots: 0,
            dotted: py_dotted(node, text)?,
        }),
        "relative_import" => {
            let mut cursor = node.walk();
            let mut dots = 0;
            let mut dotted = String::new();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "import_prefix" => dots = node_text(child, text).matches('.').count(),
                    "dotted_name" => dotted = py_dotted(child, text)?,
                    _ => return None,
                }
            }
            (dots > 0).then_some(PyModule { dots, dotted })
        }
        _ => None,
    }
}

/// A module's dotted path from directory parts, for a module file or a package
/// directory.
fn py_target_path(hit: &PyHit) -> Option<String> {
    match (&hit.dir, &hit.file) {
        (Some(dir), _) => Some(dir.clone()),
        (None, Some(file)) => file
            .strip_suffix(".py")
            .or_else(|| file.strip_suffix(".pyi"))
            .map(str::to_owned),
        (None, None) => None,
    }
}

/// The text between a Python string's quotes, when it has no interpolation or
/// escapes.
fn py_string_value<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    let mut content = None;
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "string_content" => content = Some(node_text(child, text)),
            "string_start" | "string_end" => {}
            _ => return None,
        }
    }
    content
}

/// The dotted chain of an attribute expression such as `a.b.c`.
fn py_attribute_chain(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    match node.kind() {
        "identifier" => Some(node_text(node, text).to_owned()),
        "attribute" => {
            let object = node.child_by_field_name("object")?;
            let attribute = node.child_by_field_name("attribute")?;
            Some(format!(
                "{}.{}",
                py_attribute_chain(object, text)?,
                node_text(attribute, text)
            ))
        }
        _ => None,
    }
}

/// The nodes of one Python file that the planner reads.
#[derive(Default)]
struct PyNodes<'t> {
    imports: Vec<tree_sitter::Node<'t>>,
    froms: Vec<tree_sitter::Node<'t>>,
    calls: Vec<tree_sitter::Node<'t>>,
    strings: Vec<tree_sitter::Node<'t>>,
    attributes: Vec<tree_sitter::Node<'t>>,
    identifiers: Vec<tree_sitter::Node<'t>>,
}

impl Planner<'_> {
    /// Directories absolute imports in a file at `location` may start from:
    /// its own directory and every one above it, then `src`-style roots.
    fn py_roots(&self, location: &str) -> Vec<String> {
        let mut roots = Vec::new();
        let mut dir = parent_dir(location);
        loop {
            roots.push(dir.to_owned());
            if dir.is_empty() {
                break;
            }
            dir = parent_dir(dir);
        }
        for root in PY_SOURCE_ROOTS {
            if has_dir(&self.before, root)
                && !self.before.contains(&format!("{root}/__init__.py"))
                && !roots.iter().any(|known| known == root)
            {
                roots.push((*root).to_owned());
            }
        }
        roots
    }

    /// What `module` names from a file at `location`, and for an absolute
    /// import the root it was found under.
    fn py_resolve(
        &self,
        files: &BTreeSet<String>,
        location: &str,
        module: &PyModule,
    ) -> Option<(PyHit, Option<String>)> {
        if module.dots > 0 {
            let mut base = parent_dir(location).to_owned();
            for _ in 1..module.dots {
                if base.is_empty() {
                    return None;
                }
                base = parent_dir(&base).to_owned();
            }
            if module.dots > 1
                && base.is_empty()
                && !files.contains("__init__.py")
                && !files.contains("__init__.pyi")
            {
                return None;
            }
            let parts: Vec<&str> = if module.dotted.is_empty() {
                Vec::new()
            } else {
                module.dotted.split('.').collect()
            };
            return py_lookup(files, &base, &parts).map(|hit| (hit, None));
        }
        let parts: Vec<&str> = module.dotted.split('.').collect();
        let mut namespace = None;
        for root in self.py_roots(location) {
            match py_lookup(files, &root, &parts) {
                Some(hit) if hit.file.is_some() => return Some((hit, Some(root))),
                Some(hit) => {
                    namespace.get_or_insert((hit, Some(root)));
                }
                None => {}
            }
        }
        namespace
    }

    fn py_moved(&self, hit: PyHit) -> PyHit {
        if hit.file.as_deref() == Some(self.old.as_str()) {
            PyHit {
                file: Some(self.new.clone()),
                dir: hit.dir,
            }
        } else {
            hit
        }
    }

    /// How a file moving from `orig_location` to `location` spells `desired`
    /// in the style of `original`: absolute from the same root, or relative. A
    /// relative import climbs strictly higher than its original anchor only
    /// into a regular package, and never to the workspace root.
    fn py_module_text(
        &self,
        orig_location: &str,
        location: &str,
        desired: &PyHit,
        original: &PyModule,
        root: Option<&str>,
    ) -> Option<String> {
        let target = py_target_path(desired)?;
        let text = if original.dots == 0 {
            let root = root?;
            let rest = if root.is_empty() {
                target.as_str()
            } else {
                target.strip_prefix(root)?.strip_prefix('/')?
            };
            let parts = segments(rest);
            if parts.is_empty() || !parts.iter().all(|part| py_identifier(part)) {
                return None;
            }
            parts.join(".")
        } else {
            let orig_from = segments(parent_dir(orig_location));
            let orig_anchor = &orig_from[..orig_from.len().saturating_sub(original.dots - 1)];
            let from = segments(parent_dir(location));
            let to = segments(&target);
            let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
            if common == 0 {
                return None;
            }
            let dots = from.len() - common + 1;
            let new_anchor = &from[..common];
            if dots > 1 && !new_anchor.starts_with(orig_anchor) {
                let anchor = new_anchor.join("/");
                if !self.after.contains(&format!("{anchor}/__init__.py"))
                    && !self.after.contains(&format!("{anchor}/__init__.pyi"))
                {
                    return None;
                }
            }
            let rest = &to[common..];
            if !rest.iter().all(|part| py_identifier(part)) {
                return None;
            }
            format!("{}{}", ".".repeat(dots), rest.join("."))
        };
        let parsed = match text.trim_start_matches('.') {
            dotted if text.starts_with('.') => PyModule {
                dots: text.len() - dotted.len(),
                dotted: dotted.to_owned(),
            },
            _ => PyModule {
                dots: 0,
                dotted: text.clone(),
            },
        };
        let found = self.py_resolve(&self.after, location, &parsed)?.0;
        (found == *desired).then_some(text)
    }

    /// Rewrites absolute and relative imports of OLD in every Python file and
    /// the moved file's own relative imports. Returns whether imports are
    /// rewritten: a package `__init__` move only lists them.
    fn plan_python(&mut self) -> bool {
        let init = |file: &str| matches!(file_name(file), "__init__.py" | "__init__.pyi");
        let rewrite = !(init(&self.old) || init(&self.new));
        if !rewrite {
            self.notes.push(
                "moving a package's __init__ file changes the package itself; imports of it are listed for review, not rewritten".to_owned(),
            );
        }
        // Dotted names of OLD under the import roots, for strings that name it.
        let mut old_names = BTreeSet::new();
        for root in std::iter::once("").chain(PY_SOURCE_ROOTS.iter().copied()) {
            let rest = if root.is_empty() {
                Some(self.old.as_str())
            } else {
                self.old
                    .strip_prefix(root)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            if let Some(name) = rest
                .and_then(|rest| {
                    rest.strip_suffix(".py")
                        .or_else(|| rest.strip_suffix(".pyi"))
                })
                .map(|rest| rest.replace('/', "."))
                && name.split('.').all(py_identifier)
            {
                old_names.insert(name);
            }
        }
        let stem = |file: &str| {
            let name = file_name(file);
            name.strip_suffix(".pyi")
                .or_else(|| name.strip_suffix(".py"))
                .unwrap_or(name)
                .to_owned()
        };
        let (old_stem, new_stem) = (stem(&self.old), stem(&self.new));
        for file in self.files_of(Family::Python) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            // Every import of a module spells its name, except `from . import`
            // forms of a package, whose `__init__` moves are not rewritten.
            if rewrite
                && file != self.old
                && !source.text.contains(old_stem.as_str())
                && !source.text.contains(new_stem.as_str())
            {
                continue;
            }
            let Some(tree) = parse_tree(Grammar::Python, &source.text) else {
                continue;
            };
            let mut nodes = PyNodes::default();
            walk_tree(&tree, |node| {
                match node.kind() {
                    "import_statement" => nodes.imports.push(node),
                    "import_from_statement" => nodes.froms.push(node),
                    "call" => nodes.calls.push(node),
                    "string" => nodes.strings.push(node),
                    "attribute" => nodes.attributes.push(node),
                    "identifier" => nodes.identifiers.push(node),
                    _ => {}
                }
                true
            });
            for &node in &nodes.imports {
                self.plan_py_import(&source, node, &nodes, rewrite);
            }
            for &node in &nodes.froms {
                self.plan_py_from(&source, node, rewrite);
            }
            self.plan_py_mentions(&source, &nodes, &old_names);
        }
        rewrite
    }

    /// `import a.b.old` and `import a.b.old as m`. Without an alias the
    /// module's dotted uses in the file are rewritten with it, or neither is.
    fn plan_py_import(
        &mut self,
        source: &Source,
        node: tree_sitter::Node<'_>,
        nodes: &PyNodes<'_>,
        rewrite: bool,
    ) {
        let text = source.text.as_str();
        let file = source.path.as_str();
        let mut cursor = node.walk();
        let items: Vec<_> = node.children_by_field_name("name", &mut cursor).collect();
        for item in items {
            let (name, aliased) = if item.kind() == "aliased_import" {
                let Some(name) = item.child_by_field_name("name") else {
                    continue;
                };
                (name, true)
            } else {
                (item, false)
            };
            let Some(dotted) = py_dotted(name, text) else {
                continue;
            };
            let module = PyModule { dots: 0, dotted };
            let Some((hit, root)) = self.py_resolve(&self.before, file, &module) else {
                continue;
            };
            let line = line_of(text, name.start_byte());
            let located = self.located(file).to_owned();
            if hit.file.as_deref() != Some(self.old.as_str()) {
                let after = self
                    .py_resolve(&self.after, &located, &module)
                    .map(|found| found.0);
                if after.as_ref() != Some(&hit) {
                    let reason = format!(
                        "after the move this import resolves to {} instead of {}; not rewritten",
                        after
                            .and_then(|found| found.file.or(found.dir))
                            .unwrap_or_else(|| "no module".into()),
                        hit.file.or(hit.dir).unwrap_or_default()
                    );
                    self.flag(file, line, &module.dotted, reason);
                }
                continue;
            }
            if !rewrite {
                self.flag(
                    file,
                    line,
                    &module.dotted,
                    "imports the moved package __init__; not rewritten",
                );
                continue;
            }
            let desired = self.py_moved(hit);
            let Some(new_dotted) =
                self.py_module_text(file, &located, &desired, &module, root.as_deref())
            else {
                let reason = format!(
                    "{} has no importable module name from here; not rewritten",
                    self.new
                );
                self.flag(file, line, &module.dotted, reason);
                continue;
            };
            if aliased {
                self.edit(source, name.byte_range(), new_dotted);
                continue;
            }
            // `import a.b.old` binds `a`, and the file reaches the module as
            // `a.b.old`: rewrite those chains too, or nothing at all.
            let old_top = module.dotted.split('.').next().unwrap_or_default();
            let new_top = new_dotted.split('.').next().unwrap_or_default();
            let chains: Vec<Range<usize>> = if module.dotted.contains('.') {
                nodes
                    .attributes
                    .iter()
                    .filter(|chain| {
                        py_attribute_chain(**chain, text).as_deref() == Some(module.dotted.as_str())
                    })
                    .map(|chain| chain.byte_range())
                    .collect()
            } else {
                py_references(nodes, text, old_top)
                    .into_iter()
                    .filter(|ident| py_object_of_attribute(*ident))
                    .map(|ident| ident.byte_range())
                    .collect()
            };
            let clean = chains.iter().all(|range| {
                text[range.clone()]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
                    == module.dotted
            });
            let in_chain = |ident: &tree_sitter::Node<'_>| {
                chains
                    .iter()
                    .any(|range| range.contains(&ident.start_byte()))
            };
            let loose = old_top != new_top
                && !self.py_binds(nodes, text, old_top, item.byte_range())
                && py_references(nodes, text, old_top)
                    .iter()
                    .any(|ident| !in_chain(ident));
            let taken = old_top != new_top
                && !self.py_binds(nodes, text, new_top, item.byte_range())
                && !py_references(nodes, text, new_top).is_empty();
            if !clean || loose || taken {
                let reason = if taken {
                    format!(
                        "the file already uses the name `{new_top}`, which the rewritten import would bind; not rewritten"
                    )
                } else {
                    format!(
                        "the file uses `{old_top}` beyond `{}`, so rewriting the import would leave it unbound; not rewritten",
                        module.dotted
                    )
                };
                self.flag(file, line, &module.dotted, reason);
                continue;
            }
            self.edit(source, name.byte_range(), new_dotted.clone());
            for range in chains {
                self.edit(source, range, new_dotted.clone());
            }
        }
    }

    /// Whether an import other than the one at `except` binds `name` in the file.
    fn py_binds(&self, nodes: &PyNodes<'_>, text: &str, name: &str, except: Range<usize>) -> bool {
        nodes.imports.iter().chain(&nodes.froms).any(|statement| {
            let mut cursor = statement.walk();
            statement
                .children_by_field_name("name", &mut cursor)
                .any(|item| {
                    if item.byte_range() == except {
                        return false;
                    }
                    let bound = if item.kind() == "aliased_import" {
                        item.child_by_field_name("alias")
                            .map(|alias| node_text(alias, text).to_owned())
                    } else if statement.kind() == "import_statement" {
                        py_dotted(item, text)
                            .map(|dotted| dotted.split('.').next().unwrap_or_default().to_owned())
                    } else {
                        py_dotted(item, text)
                    };
                    bound.as_deref() == Some(name)
                })
        })
    }

    /// `from MODULE import names`: MODULE may be OLD, or a package OLD is a
    /// submodule of, or, in the moved file, a relative import to keep.
    fn plan_py_from(&mut self, source: &Source, node: tree_sitter::Node<'_>, rewrite: bool) {
        let text = source.text.as_str();
        let file = source.path.as_str();
        let Some(module_node) = node.child_by_field_name("module_name") else {
            return;
        };
        let Some(module) = py_module(module_node, text) else {
            return;
        };
        let shown = node_text(module_node, text).to_owned();
        let line = line_of(text, module_node.start_byte());
        let located = self.located(file).to_owned();
        let Some((hit, root)) = self.py_resolve(&self.before, file, &module) else {
            if file == self.old && module.dots > 0 && parent_dir(&self.old) != parent_dir(&self.new)
            {
                self.flag(
                    file,
                    line,
                    &shown,
                    "relative import in the moved file names no workspace module; not rewritten",
                );
            }
            return;
        };
        if hit.file.as_deref() == Some(self.old.as_str()) {
            if !rewrite {
                self.flag(
                    file,
                    line,
                    &shown,
                    "imports the moved package __init__; not rewritten",
                );
                return;
            }
            let desired = self.py_moved(hit);
            match self.py_module_text(file, &located, &desired, &module, root.as_deref()) {
                Some(new) => self.edit(source, module_node.byte_range(), new),
                None => {
                    let reason = format!(
                        "{} has no importable module name from here; not rewritten",
                        self.new
                    );
                    self.flag(file, line, &shown, reason);
                }
            }
            return;
        }
        // Names imported from a package that OLD is a submodule of.
        let mut cursor = node.walk();
        let names: Vec<(tree_sitter::Node<'_>, bool)> = node
            .children_by_field_name("name", &mut cursor)
            .filter_map(|item| {
                if item.kind() == "aliased_import" {
                    Some((item.child_by_field_name("name")?, true))
                } else {
                    Some((item, false))
                }
            })
            .collect();
        let submodule = |planner: &Self, name: tree_sitter::Node<'_>| {
            let dir = hit.dir.as_deref()?;
            let dotted = py_dotted(name, text)?;
            (!dotted.contains('.')
                && py_lookup(&planner.before, dir, &[dotted.as_str()])?
                    .file
                    .as_deref()
                    == Some(planner.old.as_str()))
            .then_some(dotted)
        };
        let importing: Vec<(tree_sitter::Node<'_>, bool, String)> = names
            .iter()
            .filter_map(|&(name, aliased)| Some((name, aliased, submodule(self, name)?)))
            .collect();
        if let [(name, aliased, old_name)] = importing.as_slice() {
            let name_line = line_of(text, name.start_byte());
            if !rewrite {
                self.flag(
                    file,
                    name_line,
                    old_name,
                    "imports the moved package __init__; not rewritten",
                );
                return;
            }
            let new_stem = file_name(&self.new)
                .trim_end_matches(".pyi")
                .trim_end_matches(".py")
                .to_owned();
            if !py_identifier(&new_stem) {
                let reason = format!(
                    "{} is not an importable module name; not rewritten",
                    self.new
                );
                self.flag(file, name_line, old_name, reason);
                return;
            }
            let new_dir = parent_dir(&self.new).to_owned();
            let replacement = if *aliased || new_stem == *old_name {
                new_stem.clone()
            } else {
                format!("{new_stem} as {old_name}")
            };
            if hit.dir.as_deref() == Some(new_dir.as_str()) {
                self.edit(source, name.byte_range(), replacement);
                return;
            }
            if names.len() > 1 {
                let reason = format!(
                    "imports {old_name} with other names from {shown}; {} is in another package, so split the import by hand",
                    self.new
                );
                self.flag(file, name_line, old_name, reason);
                return;
            }
            let desired = py_lookup(&self.after, &new_dir, &[]);
            let text_new = desired.and_then(|desired| {
                self.py_module_text(file, &located, &desired, &module, root.as_deref())
            });
            match text_new {
                Some(new_module) => {
                    self.edit(source, module_node.byte_range(), new_module);
                    self.edit(source, name.byte_range(), replacement);
                }
                None => {
                    let dest = if new_dir.is_empty() {
                        "the workspace root"
                    } else {
                        new_dir.as_str()
                    };
                    let reason =
                        format!("{dest} has no importable package name from here; not rewritten");
                    self.flag(file, name_line, old_name, reason);
                }
            }
            return;
        }
        if importing.len() > 1 {
            self.flag(
                file,
                line,
                &shown,
                "imports the moved module more than once; not rewritten",
            );
            return;
        }
        // Anything else must name the same module after the move.
        let after = self
            .py_resolve(&self.after, &located, &module)
            .map(|found| found.0);
        if after.as_ref() == Some(&hit) {
            return;
        }
        if file != self.old {
            let reason = format!(
                "after the move this import resolves to {} instead of {}; not rewritten",
                after
                    .and_then(|found| found.file.or(found.dir))
                    .unwrap_or_else(|| "no module".into()),
                hit.file.clone().or(hit.dir.clone()).unwrap_or_default()
            );
            self.flag(file, line, &shown, reason);
            return;
        }
        match self.py_module_text(file, &located, &hit, &module, root.as_deref()) {
            Some(new) => self.edit(source, module_node.byte_range(), new),
            None => self.flag(
                file,
                line,
                &shown,
                "no import written like this one reaches the same module from the new location; not rewritten",
            ),
        }
    }

    /// `importlib.import_module("…")`, `__import__("…")` and other strings that
    /// name OLD's module, which are listed, never edited.
    fn plan_py_mentions(
        &mut self,
        source: &Source,
        nodes: &PyNodes<'_>,
        old_names: &BTreeSet<String>,
    ) {
        let text = source.text.as_str();
        let file = source.path.as_str();
        let mut flagged = Vec::new();
        for call in &nodes.calls {
            let Some(function) = call.child_by_field_name("function") else {
                continue;
            };
            if !matches!(
                node_text(function, text),
                "importlib.import_module" | "import_module" | "__import__"
            ) {
                continue;
            }
            let Some(argument) = call
                .child_by_field_name("arguments")
                .and_then(|arguments| arguments.named_child(0))
            else {
                continue;
            };
            let Some(value) = py_string_value(argument, text) else {
                continue;
            };
            let dots = value.bytes().take_while(|&b| b == b'.').count();
            let module = PyModule {
                dots,
                dotted: value[dots..].to_owned(),
            };
            let names_old = !value.is_empty()
                && self
                    .py_resolve(&self.before, file, &module)
                    .is_some_and(|(hit, _)| hit.file.as_deref() == Some(self.old.as_str()));
            if names_old || old_names.contains(value) {
                flagged.push(argument.byte_range());
                self.flag(
                    file,
                    line_of(text, argument.start_byte()),
                    value,
                    "dynamic import of the moved module; not rewritten",
                );
            }
        }
        for string in &nodes.strings {
            if flagged.contains(&string.byte_range()) {
                continue;
            }
            let Some(value) = py_string_value(*string, text) else {
                continue;
            };
            let names = old_names.iter().any(|name| {
                name.contains('.')
                    && (value == name
                        || value
                            .strip_prefix(name.as_str())
                            .is_some_and(|rest| rest.starts_with('.')))
            });
            if names {
                self.flag(
                    file,
                    line_of(text, string.start_byte()),
                    value,
                    "string names the moved module; not rewritten",
                );
            }
        }
    }
}

/// The identifiers named `name` that refer to a binding: not in an import, and
/// not the attribute name in `x.name` or a keyword in `f(name=…)`.
fn py_references<'t>(nodes: &PyNodes<'t>, text: &str, name: &str) -> Vec<tree_sitter::Node<'t>> {
    nodes
        .identifiers
        .iter()
        .copied()
        .filter(|ident| node_text(*ident, text) == name && !in_import(*ident))
        .filter(|ident| {
            ident.parent().is_none_or(|parent| {
                let field = |field: &str| {
                    parent
                        .child_by_field_name(field)
                        .is_some_and(|child| child.id() == ident.id())
                };
                !((parent.kind() == "attribute" && field("attribute"))
                    || (parent.kind() == "keyword_argument" && field("name")))
            })
        })
        .collect()
}

/// Whether an identifier is the object of an attribute, as `m` in `m.f`.
fn py_object_of_attribute(ident: tree_sitter::Node<'_>) -> bool {
    ident.parent().is_some_and(|parent| {
        parent.kind() == "attribute"
            && parent
                .child_by_field_name("object")
                .is_some_and(|object| object.id() == ident.id())
    })
}

fn in_import(node: tree_sitter::Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if matches!(
            parent.kind(),
            "import_statement" | "import_from_statement" | "future_import_statement"
        ) {
            return true;
        }
        current = parent.parent();
    }
    false
}

// ---------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------

fn go_identifier(name: &str) -> bool {
    const KEYWORDS: &str = "break case chan const continue default defer else fallthrough for \
        func go goto if import interface map package range return select struct switch type var";
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
        && !KEYWORDS
            .split_ascii_whitespace()
            .any(|keyword| keyword == name)
}

/// One Go import spec: its path literal's content and the name it binds.
struct GoImport {
    content: Range<usize>,
    value: String,
    name: Option<String>,
    escaped: bool,
}

fn go_imports(tree: &tree_sitter::Tree, text: &str) -> Vec<GoImport> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    walk_tree(tree, |node| {
        if node.kind() == "import_spec"
            && let Some(path) = node.child_by_field_name("path")
        {
            let range = path.byte_range();
            if range.len() >= 2
                && let (Some(&open), Some(&close)) =
                    (bytes.get(range.start), bytes.get(range.end - 1))
                && matches!(open, b'"' | b'`')
                && open == close
                && let Some(raw_value) = text.get(range.start + 1..range.end - 1)
            {
                let content = range.start + 1..range.end - 1;
                let value = raw_value.to_owned();
                found.push(GoImport {
                    escaped: path.kind() == "interpreted_string_literal" && value.contains('\\'),
                    content,
                    value,
                    name: node
                        .child_by_field_name("name")
                        .map(|name| node_text(name, text).to_owned()),
                });
            }
        }
        !matches!(node.kind(), "function_declaration" | "method_declaration")
    });
    found
}

/// The package clause's name and its bytes.
fn go_package(tree: &tree_sitter::Tree, text: &str) -> Option<(String, Range<usize>)> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let clause = root
        .named_children(&mut cursor)
        .find(|child| child.kind() == "package_clause")?;
    let mut inner = clause.walk();
    let name = clause
        .named_children(&mut inner)
        .find(|child| child.kind() == "package_identifier")?;
    Some((node_text(name, text).to_owned(), name.byte_range()))
}

/// The exported names a Go file declares at its top level.
fn go_exports(tree: &tree_sitter::Tree, text: &str) -> BTreeSet<String> {
    let mut names = go_top_names(tree, text);
    names.retain(|name| name.chars().next().is_some_and(char::is_uppercase));
    names
}

/// The first place a Go file names each of `names` as a plain identifier.
fn go_mentions(
    tree: &tree_sitter::Tree,
    text: &str,
    names: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    walk_tree(tree, |node| {
        if matches!(node.kind(), "identifier" | "type_identifier")
            && names.contains(node_text(node, text))
        {
            found
                .entry(node_text(node, text).to_owned())
                .or_insert(node.start_byte());
        }
        true
    });
    found
}

/// The names a Go file declares at its top level, methods aside.
fn go_top_names(tree: &tree_sitter::Tree, text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for declaration in root.named_children(&mut cursor) {
        match declaration.kind() {
            "function_declaration" => {
                if let Some(name) = declaration.child_by_field_name("name") {
                    names.insert(node_text(name, text).to_owned());
                }
            }
            "type_declaration" | "const_declaration" | "var_declaration" => {
                let mut stack = vec![declaration];
                while let Some(node) = stack.pop() {
                    let mut inner = node.walk();
                    for child in node.named_children(&mut inner) {
                        if child.kind().ends_with("_spec") || child.kind() == "type_alias" {
                            let mut specs = child.walk();
                            for name in child.children_by_field_name("name", &mut specs) {
                                names.insert(node_text(name, text).to_owned());
                            }
                        } else if child.kind().ends_with("_spec_list") {
                            stack.push(child);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    names.remove("_");
    names.remove("init");
    names
}

/// The names from `exports` that a file reaches through the package it
/// imports as `local`.
fn go_uses(
    tree: &tree_sitter::Tree,
    text: &str,
    local: &str,
    exports: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    walk_tree(tree, |node| {
        let pair = match node.kind() {
            "selector_expression" => node
                .child_by_field_name("operand")
                .zip(node.child_by_field_name("field")),
            "qualified_type" => node
                .child_by_field_name("package")
                .zip(node.child_by_field_name("name")),
            _ => None,
        };
        if let Some((package, name)) = pair
            && node_text(package, text) == local
            && exports.contains(node_text(name, text))
        {
            used.insert(node_text(name, text).to_owned());
        }
        true
    });
    used
}

/// A file that imports the moved file's package.
struct GoImporter {
    source: Source,
    import: GoImport,
    /// Exported names of the moved file it uses through the import.
    uses: BTreeSet<String>,
    /// Whether it already imports the destination package too.
    imports_new: bool,
}

impl Planner<'_> {
    /// The directory of the `go.mod` that governs `file`.
    fn go_mod_dir(&self, file: &str) -> Option<String> {
        let mut dir = parent_dir(file).to_owned();
        loop {
            if self.ws.root.join(join_dir(&dir, "go.mod")).is_file() {
                return Some(dir);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent_dir(&dir).to_owned();
        }
    }

    /// Go imports name directories. A move within one changes no import. A
    /// package's only file moved within its module to a directory of the same
    /// package, or of none, takes its importers along. Any other move to
    /// another directory lists what it breaks for review.
    fn plan_go(&mut self) {
        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        if old_dir == new_dir {
            self.notes.push(
                "same directory: Go imports name the package directory, so no import changes"
                    .to_owned(),
            );
            return;
        }
        let Some(source) = self.read(&self.old.clone()) else {
            return;
        };
        let Some(tree) = parse_tree(Grammar::Go, &source.text) else {
            return;
        };
        let Some((package, clause)) = go_package(&tree, &source.text) else {
            self.notes.push(format!(
                "{} has no package clause; Go imports were not rewritten",
                self.old
            ));
            return;
        };
        let has_init = {
            let root = tree.root_node();
            let mut cursor = root.walk();
            root.named_children(&mut cursor).any(|decl| {
                decl.kind() == "function_declaration"
                    && decl
                        .child_by_field_name("name")
                        .is_some_and(|name| node_text(name, &source.text) == "init")
            })
        };
        let old = self.old.clone();
        for (at, line) in source.text.lines().enumerate() {
            if let Some(patterns) = line.trim_start().strip_prefix("//go:embed") {
                self.flag(
                    &old,
                    at + 1,
                    patterns.trim(),
                    "go:embed patterns resolve from the package directory; check them",
                );
            }
        }
        let go_in = |dir: &str| -> Vec<String> {
            self.before
                .iter()
                .filter(|file| file.ends_with(".go") && parent_dir(file) == dir)
                .filter(|file| **file != self.old)
                .cloned()
                .collect()
        };
        let mut siblings = Vec::new();
        for file in go_in(&old_dir) {
            let is_external_test = !package.ends_with("_test")
                && self.read(&file).is_some_and(|sibling| {
                    parse_tree(Grammar::Go, &sibling.text)
                        .and_then(|t| go_package(&t, &sibling.text))
                        .is_some_and(|(name, _)| name.ends_with("_test"))
                });
            if !is_external_test {
                siblings.push(file);
            }
        }
        let residents = go_in(&new_dir);
        let moved_names = go_top_names(&tree, &source.text);
        let mut resident_package = None;
        let mut clashes = BTreeSet::new();
        for file in &residents {
            let Some(resident) = self.read(file) else {
                continue;
            };
            let Some(resident_tree) = parse_tree(Grammar::Go, &resident.text) else {
                continue;
            };
            let Some((name, _)) = go_package(&resident_tree, &resident.text) else {
                continue;
            };
            if name.ends_with("_test") && !package.ends_with("_test") {
                continue;
            }
            if name == package {
                let names = go_top_names(&resident_tree, &resident.text);
                clashes.extend(moved_names.intersection(&names).cloned());
            }
            resident_package.get_or_insert(name);
        }
        if !clashes.is_empty() {
            let names: Vec<&str> = clashes.iter().map(String::as_str).collect();
            let reason = format!(
                "declares {}, which files in {new_dir} already declare; not merged",
                names.join(", ")
            );
            self.flag(&old, line_of(&source.text, clause.start), "package", reason);
        }
        let (Some(old_path), Some(new_path)) = (
            crate::source::go_module_import_path(self.ws, &self.old),
            crate::source::go_module_import_path(self.ws, &self.new),
        ) else {
            self.notes.push(
                "no go.mod module path covers both directories, so Go imports were not rewritten"
                    .to_owned(),
            );
            if !siblings.is_empty() {
                let label = if old_dir.is_empty() {
                    "the original directory"
                } else {
                    old_dir.as_str()
                };
                self.plan_go_split(&source, &tree, &package, &siblings, label);
            }
            if let Some(ref resident) = resident_package
                && *resident != package
            {
                let line = line_of(&source.text, clause.start);
                let reason = format!(
                    "files already in {new_dir} are package {resident}; change the package clause by hand"
                );
                self.flag(&old, line, &format!("package {package}"), reason);
            } else if resident_package.is_none()
                && package != "main"
                && !new_dir.is_empty()
                && package != file_name(&new_dir)
            {
                let line = line_of(&source.text, clause.start);
                let reason = format!(
                    "moved into directory {new_dir}/ with package {package}; update the package clause and callers by hand"
                );
                self.flag(&old, line, &format!("package {package}"), reason);
            }
            return;
        };
        let same_module = self.go_mod_dir(&self.old) == self.go_mod_dir(&self.new);
        let exports = go_exports(&tree, &source.text);
        let whole = same_module
            && siblings.is_empty()
            && clashes.is_empty()
            && resident_package
                .as_deref()
                .is_none_or(|resident| resident == package);

        let mut importers = Vec::new();
        for file in self.files_of(Family::Go) {
            if file == self.old
                || segments(&file)
                    .iter()
                    .any(|part| matches!(*part, "vendor" | "testdata"))
            {
                continue;
            }
            let Some(caller) = self.read(&file) else {
                continue;
            };
            if !caller.text.contains(old_path.as_str()) {
                continue;
            }
            let Some(caller_tree) = parse_tree(Grammar::Go, &caller.text) else {
                continue;
            };
            let imports = go_imports(&caller_tree, &caller.text);
            let imports_new = imports.iter().any(|import| import.value == new_path);
            for import in imports {
                if import.value != old_path {
                    continue;
                }
                let local = import.name.clone().unwrap_or_else(|| package.clone());
                let uses = go_uses(&caller_tree, &caller.text, &local, &exports);
                importers.push(GoImporter {
                    source: Source {
                        path: caller.path.clone(),
                        text: caller.text.clone(),
                        digest: caller.digest.clone(),
                    },
                    import,
                    uses,
                    imports_new,
                });
            }
        }
        for import in go_imports(&tree, &source.text) {
            if import.value == new_path {
                let line = line_of(&source.text, import.content.start);
                self.flag(
                    &old,
                    line,
                    &import.value,
                    "the moved file imports its own new package; remove that import by hand",
                );
            }
        }
        if whole {
            self.plan_go_whole(&importers, &new_path, &new_dir);
            let base = file_name(&new_dir);
            let conventional = package == file_name(&old_dir);
            if package != "main" && package != base && resident_package.is_none() && conventional {
                let unaliased = importers
                    .iter()
                    .filter(|importer| importer.import.name.is_none())
                    .count();
                if go_identifier(base) && unaliased == 0 {
                    self.edit(&source, clause, base.to_owned());
                } else if new_dir.is_empty() {
                    self.notes
                        .push(format!("kept `package {package}` at module root"));
                } else if !go_identifier(base) {
                    self.notes.push(format!(
                        "kept `package {package}` in {new_dir}: `{base}` is not a valid Go package identifier"
                    ));
                } else {
                    self.notes.push(format!(
                        "kept `package {package}` in {new_dir}: renaming it would change the qualifier in {unaliased} importing file(s)"
                    ));
                }
            }
            return;
        }
        if !same_module {
            self.notes.push(format!(
                "{} and {} are in different Go modules, so imports were not rewritten",
                self.old, self.new
            ));
        }
        for importer in &importers {
            let line = line_of(&importer.source.text, importer.import.content.start);
            let reason = if siblings.is_empty() {
                format!("imports {old_path}, which has no Go files after the move; not rewritten")
            } else if importer.import.name.as_deref() == Some(".") {
                format!(
                    "dot-imports {old_path}; declarations of the moved file now belong to {new_path}"
                )
            } else if importer.import.name.as_deref() == Some("_") && has_init {
                format!(
                    "blank-imports {old_path} for side effects; the moved file defines init(), which now belongs to {new_path}"
                )
            } else if !importer.uses.is_empty() {
                let names: Vec<&str> = importer.uses.iter().map(String::as_str).collect();
                format!(
                    "uses {} from the moved file, which now belongs to {new_path}; not rewritten",
                    names.join(", ")
                )
            } else {
                continue;
            };
            self.flag(&importer.source.path, line, &importer.import.value, reason);
        }
        if !siblings.is_empty() {
            self.notes.push(format!(
                "package {old_path} keeps its other files, so imports of it were left as they are"
            ));
            self.plan_go_split(&source, &tree, &package, &siblings, &old_path);
        }
        if let Some(ref resident) = resident_package
            && *resident != package
        {
            let line = line_of(&source.text, clause.start);
            let reason = format!(
                "files already in {new_dir} are package {resident}; change the package clause by hand"
            );
            self.flag(&old, line, &format!("package {package}"), reason);
        } else if resident_package.is_none()
            && package != "main"
            && !new_dir.is_empty()
            && package != file_name(&new_dir)
        {
            let line = line_of(&source.text, clause.start);
            let reason = format!(
                "moved into directory {new_dir}/ with package {package}; update the package clause and callers by hand"
            );
            self.flag(&old, line, &format!("package {package}"), reason);
        }
    }

    /// Rewrites every import of the moved package's old path, unless the
    /// importer already imports the new one or may not import it.
    fn plan_go_whole(&mut self, importers: &[GoImporter], new_path: &str, new_dir: &str) {
        for importer in importers {
            let line = line_of(&importer.source.text, importer.import.content.start);
            let file = importer.source.path.as_str();
            let reason = if importer.import.escaped {
                "import path uses escapes; not rewritten".to_owned()
            } else if importer.imports_new {
                format!("already imports {new_path}; merge the two imports by hand")
            } else if let Some(scope) = go_internal_scope(new_dir)
                && !(scope.is_empty() || file.starts_with(&format!("{scope}/")))
            {
                format!("{new_path} is internal to {scope}/, so this file may not import it")
            } else {
                self.edit(&importer.source, importer.import.content.clone(), new_path);
                continue;
            };
            self.flag(file, line, &importer.import.value, reason);
        }
    }

    /// Lists the references between the moved file and the files of the
    /// package it leaves, which no longer compile together.
    fn plan_go_split(
        &mut self,
        source: &Source,
        tree: &tree_sitter::Tree,
        package: &str,
        siblings: &[String],
        old_path: &str,
    ) {
        let moved_names = go_top_names(tree, &source.text);
        let mut staying = BTreeMap::new();
        for file in siblings {
            let Some(sibling) = self.read(file) else {
                continue;
            };
            let Some(sibling_tree) = parse_tree(Grammar::Go, &sibling.text) else {
                continue;
            };
            if go_package(&sibling_tree, &sibling.text).is_none_or(|(name, _)| name != package) {
                continue;
            }
            for (name, at) in go_mentions(&sibling_tree, &sibling.text, &moved_names) {
                let reason = format!("uses {name}, which the moved file declares; not rewritten");
                self.flag(file, line_of(&sibling.text, at), &name, reason);
            }
            for name in go_top_names(&sibling_tree, &sibling.text) {
                staying.entry(name).or_insert_with(|| file.clone());
            }
        }
        let names: BTreeSet<String> = staying.keys().cloned().collect();
        let old = self.old.clone();
        for (name, at) in go_mentions(tree, &source.text, &names) {
            let reason = format!(
                "uses {name}, declared in {}, which stays in {old_path}; not rewritten",
                staying[&name]
            );
            self.flag(&old, line_of(&source.text, at), &name, reason);
        }
    }
}

/// The directory whose tree may import packages under `dir`, when `dir` is
/// inside an `internal` directory.
fn go_internal_scope(dir: &str) -> Option<String> {
    let parts = segments(dir);
    let at = parts.iter().rposition(|part| *part == "internal")?;
    Some(parts[..at].join("/"))
}

// ---------------------------------------------------------------------------
// C and C++
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CIncludeKind {
    Quoted,
    System,
    Dynamic,
    IncludeNext,
    Unparsed,
}

struct CInclude {
    kind: CIncludeKind,
    content: Range<usize>,
    value: String,
    escaped: bool,
}

/// Formats a C/C++ or Zig relative path from `dir` to `target`, keeping a
/// leading `./` only when the original specifier wrote one.
fn relative_preserve_dot_slash(dir: &str, target: &str, keep_dot_slash: bool) -> String {
    let spec = relative_spec(dir, target);
    if keep_dot_slash {
        spec
    } else {
        spec.strip_prefix("./").unwrap_or(&spec).to_owned()
    }
}

/// Whether `spec` (which did not resolve relative to the including file)
/// matches `target` as an include-directory (`-I`) or workspace-root suffix.
fn include_dir_suffix_matches(spec: &str, target: &str) -> bool {
    let normalized = spec.replace('\\', "/");
    if let Some(abs_rest) = normalized.strip_prefix('/') {
        return abs_rest == target || abs_rest.ends_with(&format!("/{target}"));
    }
    let Some(clean) = clean_relative(&normalized) else {
        return false;
    };
    clean == target || target.ends_with(&format!("/{clean}"))
}

fn c_parse_grammar(file: &str, text: &str) -> Grammar {
    match Grammar::detect(file, text).or_else(|| Grammar::for_file(file)) {
        Some(g) if g.family() == Grammar::C => g,
        _ => Grammar::Cpp,
    }
}

fn c_includes(file: &str, text: &str) -> Option<Vec<CInclude>> {
    let primary = c_parse_grammar(file, text);
    let mut tree = parse_tree(primary, text)?;
    if primary == Grammar::C
        && tree.root_node().has_error()
        && let Some(cpp_tree) = parse_tree(Grammar::Cpp, text)
        && !cpp_tree.root_node().has_error()
    {
        tree = cpp_tree;
    }
    let mut found = Vec::new();
    walk_tree(&tree, |node| {
        match node.kind() {
            "preproc_include" => {
                if let Some(path) = node.child_by_field_name("path") {
                    let range = path.byte_range();
                    match path.kind() {
                        "string_literal"
                            if range.len() >= 2
                                && text.as_bytes().get(range.start) == Some(&b'"')
                                && text.as_bytes().get(range.end - 1) == Some(&b'"') =>
                        {
                            let content = range.start + 1..range.end - 1;
                            let value = text[content.clone()].to_owned();
                            let escaped = value.contains('\\');
                            found.push(CInclude {
                                kind: CIncludeKind::Quoted,
                                content,
                                value,
                                escaped,
                            });
                        }
                        "system_lib_string"
                            if range.len() >= 2
                                && text.as_bytes().get(range.start) == Some(&b'<')
                                && text.as_bytes().get(range.end - 1) == Some(&b'>') =>
                        {
                            let content = range.start + 1..range.end - 1;
                            let value = text[content.clone()].to_owned();
                            found.push(CInclude {
                                kind: CIncludeKind::System,
                                content,
                                value,
                                escaped: false,
                            });
                        }
                        _ => {
                            found.push(CInclude {
                                kind: CIncludeKind::Dynamic,
                                content: range.clone(),
                                value: text[range].to_owned(),
                                escaped: false,
                            });
                        }
                    }
                }
            }
            "preproc_call" => {
                if let Some(directive) = node.child_by_field_name("directive")
                    && node_text(directive, text).trim() == "#include_next"
                    && let Some(arg) = node.child_by_field_name("argument")
                {
                    found.push(CInclude {
                        kind: CIncludeKind::IncludeNext,
                        content: arg.byte_range(),
                        value: node_text(arg, text).trim().to_owned(),
                        escaped: false,
                    });
                }
            }
            _ => {}
        }
        true
    });
    if tree.root_node().has_error() {
        let mut covered: Vec<Range<usize>> = Vec::new();
        walk_tree(&tree, |node| {
            let kind = node.kind();
            if kind == "preproc_include"
                || kind == "preproc_call"
                || kind.contains("comment")
                || kind == "raw_string_literal"
                || kind == "string_literal"
            {
                covered.push(node.byte_range());
                return false;
            }
            true
        });
        let mut line_off = 0usize;
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if let Some(after_hash) = trimmed.strip_prefix('#') {
                let after_ws = after_hash.trim_start();
                if let Some(after_kw) = after_ws.strip_prefix("include").filter(|rest| {
                    rest.starts_with(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '<'))
                }) {
                    let arg = after_kw.trim();
                    let line_start = line_off + indent;
                    let line_end = line_off + line.len();
                    let is_covered = covered
                        .iter()
                        .any(|r| r.start <= line_start && line_start < r.end);
                    if !is_covered && !arg.is_empty() {
                        found.push(CInclude {
                            kind: CIncludeKind::Unparsed,
                            content: line_start..line_end,
                            value: arg.to_owned(),
                            escaped: false,
                        });
                    }
                }
            }
            line_off += line.len();
        }
    }
    Some(found)
}

impl Planner<'_> {
    /// Rewrites local quoted `#include "..."` directives that resolve
    /// unambiguously relative to their including file's directory, and reports
    /// `-I` include-dir, angle-bracket `<...>`, `#include_next`, and computed
    /// include matches under `needs_manual_review`.
    fn plan_c_family(&mut self) {
        let old_name = file_name(&self.old).to_owned();
        let new_name = file_name(&self.new).to_owned();
        let mut parser_missing = false;

        for file in self.files_of(Family::C) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            if !source.text.contains("include") && !source.text.contains("import") {
                continue;
            }
            if file != self.old
                && !source.text.contains(old_name.as_str())
                && !source.text.contains(new_name.as_str())
            {
                continue;
            }
            let Some(includes) = c_includes(&file, &source.text) else {
                parser_missing = true;
                continue;
            };
            let before_dir = parent_dir(&file).to_owned();
            let after_dir = parent_dir(self.located(&file)).to_owned();
            let file_mentions_old = source.text.contains(old_name.as_str());

            for inc in includes {
                let line = line_of(&source.text, inc.content.start);
                match inc.kind {
                    CIncludeKind::Quoted => {
                        if inc.value.starts_with('/') {
                            if include_dir_suffix_matches(&inc.value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &inc.value,
                                    "absolute include path matches the moved file; not rewritten",
                                );
                            }
                            continue;
                        }
                        if inc.escaped {
                            let normalized = inc.value.replace('\\', "/");
                            let resolved_old = join_relative(&before_dir, &normalized).as_deref()
                                == Some(self.old.as_str());
                            if resolved_old || include_dir_suffix_matches(&normalized, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &inc.value,
                                    "include path uses backslashes or escapes; not rewritten",
                                );
                            }
                            continue;
                        }
                        let before_target = join_relative(&before_dir, &inc.value)
                            .filter(|path| self.before.contains(path));
                        let after_target = join_relative(&after_dir, &inc.value)
                            .filter(|path| self.after.contains(path));

                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    let reason = format!(
                                        "after the move this include resolves to {} instead of {target}; not rewritten",
                                        after_target.as_deref().unwrap_or("no file")
                                    );
                                    self.flag(&file, line, &inc.value, reason);
                                    continue;
                                }
                                let rewritten = relative_preserve_dot_slash(
                                    &after_dir,
                                    &desired,
                                    inc.value.starts_with("./"),
                                );
                                let resolves = join_relative(&after_dir, &rewritten).as_deref()
                                    == Some(desired.as_str());
                                let printable = !rewritten.contains(['"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, inc.content.clone(), rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &inc.value,
                                        format!(
                                            "cannot express {desired} as a relative include from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    let reason = format!(
                                        "after the move this include resolves locally to {}; check include directories",
                                        self.new
                                    );
                                    self.flag(&file, line, &inc.value, reason);
                                } else if file == self.old
                                    && before_dir != after_dir
                                    && let Some(shadow) = after_target
                                {
                                    let reason = format!(
                                        "after moving into {after_dir}/, this include resolves locally to {shadow} instead of an -I include path; check it"
                                    );
                                    self.flag(&file, line, &inc.value, reason);
                                } else if include_dir_suffix_matches(&inc.value, &self.old) {
                                    self.flag(
                                        &file,
                                        line,
                                        &inc.value,
                                        "quoted include does not resolve relative to this file; may resolve to the moved file via -I include directory; not rewritten",
                                    );
                                }
                            }
                        }
                    }
                    CIncludeKind::System => {
                        if include_dir_suffix_matches(&inc.value, &self.old) {
                            self.flag(
                                &file,
                                line,
                                &format!("<{}>", inc.value),
                                "angle-bracket include may resolve to the moved file via -I / include search path; not rewritten",
                            );
                        }
                    }
                    CIncludeKind::IncludeNext => {
                        let inner = inc
                            .value
                            .trim()
                            .trim_matches(|c| matches!(c, '"' | '<' | '>'));
                        let resolved_old =
                            join_relative(&before_dir, inner).as_deref() == Some(self.old.as_str());
                        if resolved_old || include_dir_suffix_matches(inner, &self.old) {
                            self.flag(
                                &file,
                                line,
                                &format!("#include_next {}", inc.value),
                                "#include_next depends on compiler include search order; not rewritten",
                            );
                        }
                    }
                    CIncludeKind::Dynamic => {
                        if file_mentions_old {
                            self.flag(
                                &file,
                                line,
                                &format!("#include {}", inc.value),
                                "computed #include directive in a file mentioning the moved header; check it by hand",
                            );
                        }
                    }
                    CIncludeKind::Unparsed => {
                        let inner = inc
                            .value
                            .trim()
                            .trim_matches(|c| matches!(c, '"' | '<' | '>'));
                        let resolved_old =
                            join_relative(&before_dir, inner).as_deref() == Some(self.old.as_str());
                        if resolved_old || include_dir_suffix_matches(inner, &self.old) {
                            self.flag(
                                &file,
                                line,
                                &format!("#include {}", inc.value),
                                "#include inside an unparseable C/C++ construct; not rewritten",
                            );
                        }
                    }
                }
            }
        }
        if parser_missing {
            self.notes.push(
                "C/C++ grammar is not enabled in this build, so #include directives were not rewritten"
                    .to_owned(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Zig
// ---------------------------------------------------------------------------

enum ZigImport {
    Static {
        content: Range<usize>,
        value: String,
        escaped: bool,
    },
    Dynamic {
        start: usize,
        raw: String,
    },
}

struct ZigEmbed {
    start: usize,
    raw: String,
}

struct ZigStringLit {
    start: usize,
    value: String,
}

const ZIG_BUILTIN_MODULES: &[&str] = &["std", "builtin", "root"];

fn zig_imports(
    text: &str,
    collect_strings: bool,
) -> Option<(Vec<ZigImport>, Vec<ZigEmbed>, Vec<ZigStringLit>)> {
    let tree = parse_tree(Grammar::Zig, text)?;
    let mut imports = Vec::new();
    let mut embeds = Vec::new();
    let mut strings = Vec::new();
    walk_tree(&tree, |node| {
        if node.kind() == "builtin_function" {
            let mut cursor = node.walk();
            let mut builtin_name = None;
            let mut args = None;
            for child in node.named_children(&mut cursor) {
                if child.kind() == "builtin_identifier" {
                    builtin_name = Some(node_text(child, text));
                } else if child.kind() == "arguments" {
                    args = Some(child);
                }
            }
            match builtin_name {
                Some("@import") => {
                    if let Some(arg0) = args.and_then(|a| a.named_child(0)) {
                        let range = arg0.byte_range();
                        if arg0.kind() == "string"
                            && range.len() >= 2
                            && text.as_bytes().get(range.start) == Some(&b'"')
                            && text.as_bytes().get(range.end - 1) == Some(&b'"')
                        {
                            let content = range.start + 1..range.end - 1;
                            let value = text[content.clone()].to_owned();
                            let escaped = value.contains('\\');
                            imports.push(ZigImport::Static {
                                content,
                                value,
                                escaped,
                            });
                        } else {
                            imports.push(ZigImport::Dynamic {
                                start: node.start_byte(),
                                raw: node_text(node, text).to_owned(),
                            });
                        }
                    }
                    return false;
                }
                Some("@embedFile") => {
                    if let Some(arg0) = args.and_then(|a| a.named_child(0)) {
                        embeds.push(ZigEmbed {
                            start: node.start_byte(),
                            raw: node_text(arg0, text).to_owned(),
                        });
                    }
                    return false;
                }
                _ => {}
            }
        } else if collect_strings && node.kind() == "string" {
            let range = node.byte_range();
            if range.len() >= 2
                && text.as_bytes().get(range.start) == Some(&b'"')
                && text.as_bytes().get(range.end - 1) == Some(&b'"')
            {
                let value = text[range.start + 1..range.end - 1].to_owned();
                strings.push(ZigStringLit {
                    start: range.start + 1,
                    value,
                });
            }
        }
        true
    });
    Some((imports, embeds, strings))
}

impl Planner<'_> {
    /// Rewrites relative Zig `@import("...zig")` specifiers while preserving
    /// `.zig` extensions and leaving `@import("std")` / `@import("builtin")` /
    /// external package imports untouched, and reports non-relative, dynamic,
    /// `@embedFile`, and `build.zig` path references under `needs_manual_review`.
    fn plan_zig(&mut self) {
        let old_name = file_name(&self.old).to_owned();
        let old_stem = old_name
            .strip_suffix(".zig")
            .unwrap_or(&old_name)
            .to_owned();
        let old_parent_name = file_name(parent_dir(&self.old)).to_owned();
        let mut parser_missing = false;

        for file in self.files_of(Family::Zig) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            let is_build_zig = file_name(&file) == "build.zig";
            if !is_build_zig
                && !source.text.contains("@import")
                && !source.text.contains("@embedFile")
            {
                continue;
            }
            let Some((imports, embeds, strings)) = zig_imports(&source.text, is_build_zig) else {
                parser_missing = true;
                continue;
            };
            let before_dir = parent_dir(&file).to_owned();
            let after_dir = parent_dir(self.located(&file)).to_owned();

            for imp in imports {
                match imp {
                    ZigImport::Dynamic { start, raw } => {
                        self.flag(
                            &file,
                            line_of(&source.text, start),
                            &raw,
                            "dynamic @import expression cannot be statically resolved; check if it references the moved file",
                        );
                    }
                    ZigImport::Static {
                        content,
                        value,
                        escaped,
                    } => {
                        let line = line_of(&source.text, content.start);
                        if ZIG_BUILTIN_MODULES.contains(&value.as_str()) {
                            continue;
                        }
                        let is_file_spec = value.ends_with(".zig")
                            || value.starts_with("./")
                            || value.starts_with("../")
                            || value.contains('/');
                        if !is_file_spec {
                            let matches_pkg = value == old_stem
                                || (matches!(
                                    old_name.as_str(),
                                    "root.zig" | "main.zig" | "lib.zig"
                                ) && !old_parent_name.is_empty()
                                    && value == old_parent_name);
                            if matches_pkg {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "non-relative Zig package @import may map to the moved file in build.zig; not rewritten",
                                );
                            }
                            continue;
                        }
                        if value.starts_with('/') {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "non-relative absolute @import path matches the moved file; not rewritten",
                                );
                            }
                            continue;
                        }
                        if escaped {
                            if value.contains(&old_name) || value.contains(&old_stem) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "@import path uses escapes; not rewritten",
                                );
                            }
                            continue;
                        }

                        let before_target = join_relative(&before_dir, &value)
                            .filter(|path| self.before.contains(path));
                        let after_target = join_relative(&after_dir, &value)
                            .filter(|path| self.after.contains(path));

                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    let reason = format!(
                                        "after the move this @import resolves to {} instead of {target}; not rewritten",
                                        after_target.as_deref().unwrap_or("no file")
                                    );
                                    self.flag(&file, line, &value, reason);
                                    continue;
                                }
                                let rewritten = relative_preserve_dot_slash(
                                    &after_dir,
                                    &desired,
                                    value.starts_with("./"),
                                );
                                let resolves = join_relative(&after_dir, &rewritten).as_deref()
                                    == Some(desired.as_str());
                                let printable = !rewritten.contains(['"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, content, rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "cannot express {desired} as a relative @import from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    let reason = format!(
                                        "after the move this @import resolves to {}; check it",
                                        self.new
                                    );
                                    self.flag(&file, line, &value, reason);
                                } else if include_dir_suffix_matches(&value, &self.old) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        "non-relative @import path does not resolve from this file's directory; not rewritten",
                                    );
                                }
                            }
                        }
                    }
                }
            }

            if file == self.old && before_dir != after_dir {
                for embed in embeds {
                    self.flag(
                        &file,
                        line_of(&source.text, embed.start),
                        &embed.raw,
                        "@embedFile inside the moved file resolves relative to its directory; check it",
                    );
                }
            }

            if is_build_zig {
                for lit in strings {
                    let norm = lit.value.replace('\\', "/");
                    if join_relative(&before_dir, &norm).as_deref() == Some(self.old.as_str()) {
                        self.flag(
                            &file,
                            line_of(&source.text, lit.start),
                            &lit.value,
                            "build.zig references the moved file path; update it by hand",
                        );
                    }
                }
            }
        }
        if parser_missing {
            self.notes.push(
                "Zig grammar is not enabled in this build, so @import paths were not rewritten"
                    .to_owned(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Java and Kotlin
// ---------------------------------------------------------------------------

const JVM_SOURCE_ROOTS: &[&str] = &[
    "src/integrationTest/kotlin",
    "src/integrationTest/java",
    "src/main/kotlin",
    "src/test/kotlin",
    "src/main/java",
    "src/test/java",
    "src/it/kotlin",
    "src/it/java",
    "src/kotlin",
    "src/java",
    "src",
    "kotlin",
    "java",
    "tests",
    "test",
];

const JVM_MULTI_SEG_ROOTS: &[&str] = &[
    "src/integrationTest/kotlin",
    "src/integrationTest/java",
    "src/main/kotlin",
    "src/test/kotlin",
    "src/main/java",
    "src/test/java",
    "src/it/kotlin",
    "src/it/java",
    "src/kotlin",
    "src/java",
];

fn jvm_identifier(segment: &str, kotlin: bool) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_' || (!kotlin && first == '$')) {
        return false;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_' || (!kotlin && c == '$')) {
        return false;
    }
    if matches!(
        segment,
        "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "false"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "null"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "true"
            | "try"
            | "void"
            | "volatile"
            | "while"
    ) {
        return false;
    }
    if kotlin
        && matches!(
            segment,
            "as" | "fun" | "in" | "is" | "object" | "typealias" | "typeof" | "val" | "var" | "when"
        )
    {
        return false;
    }
    true
}

fn jvm_strip_source_root(dir: &str) -> Option<(String, String)> {
    for root in JVM_SOURCE_ROOTS {
        if dir == *root {
            return Some(((*root).to_owned(), String::new()));
        }
        if let Some(rest) = dir.strip_prefix(&format!("{root}/")) {
            return Some(((*root).to_owned(), rest.to_owned()));
        }
    }
    for root in JVM_MULTI_SEG_ROOTS {
        if let Some(idx) = dir.find(&format!("/{root}/")) {
            let full_root = &dir[..idx + 1 + root.len()];
            let rest = &dir[idx + 2 + root.len()..];
            return Some((full_root.to_owned(), rest.to_owned()));
        }
        if dir.ends_with(&format!("/{root}")) {
            return Some((dir.to_owned(), String::new()));
        }
    }
    None
}

enum JvmPkgMove {
    Unchanged,
    Changed { old_pkg: String, new_pkg: String },
    InvalidNewPkg { old_pkg: String, reason: String },
    ToDefaultPkg { old_pkg: String },
    FromDefaultPkg { new_pkg: String },
    Unknown,
}

fn jvm_derive_new_package(
    old_dir: &str,
    new_dir: &str,
    old_pkg: Option<&str>,
    kotlin: bool,
) -> JvmPkgMove {
    if old_dir == new_dir {
        return JvmPkgMove::Unchanged;
    }
    let Some(old_pkg) = old_pkg else {
        if let Some((_, rel)) = jvm_strip_source_root(new_dir)
            && !rel.is_empty()
        {
            let candidate = rel.replace('/', ".");
            if candidate.split('.').all(|seg| jvm_identifier(seg, kotlin)) {
                return JvmPkgMove::FromDefaultPkg { new_pkg: candidate };
            }
        }
        return JvmPkgMove::Unknown;
    };

    let old_pkg_path = old_pkg.replace('.', "/");
    let derived_root = if old_dir == old_pkg_path {
        Some("")
    } else {
        old_dir.strip_suffix(&format!("/{old_pkg_path}"))
    };
    let Some(root) = derived_root else {
        return JvmPkgMove::InvalidNewPkg {
            old_pkg: old_pkg.to_owned(),
            reason: format!(
                "declared package `{old_pkg}` does not match source directory `{old_dir}`; package and imports were not rewritten"
            ),
        };
    };

    let new_rel = if root.is_empty() {
        if let Some((_, rel)) = jvm_strip_source_root(new_dir) {
            Some(rel)
        } else {
            Some(new_dir.to_owned())
        }
    } else if new_dir == root {
        Some(String::new())
    } else if let Some(rest) = new_dir.strip_prefix(&format!("{root}/")) {
        Some(rest.to_owned())
    } else {
        jvm_strip_source_root(new_dir).map(|(_, rel)| rel)
    };

    let Some(new_rel) = new_rel else {
        return JvmPkgMove::InvalidNewPkg {
            old_pkg: old_pkg.to_owned(),
            reason: format!(
                "destination directory `{new_dir}` is outside package source root `{root}`; package and imports were not rewritten"
            ),
        };
    };
    if new_rel.is_empty() {
        return JvmPkgMove::ToDefaultPkg {
            old_pkg: old_pkg.to_owned(),
        };
    }
    let new_pkg = new_rel.replace('/', ".");
    if new_pkg == old_pkg {
        return JvmPkgMove::Unchanged;
    }
    if let Some(bad) = new_pkg.split('.').find(|seg| !jvm_identifier(seg, kotlin)) {
        return JvmPkgMove::InvalidNewPkg {
            old_pkg: old_pkg.to_owned(),
            reason: format!(
                "destination package `{new_pkg}` contains invalid identifier segment `{bad}`; package and imports were not rewritten"
            ),
        };
    }
    JvmPkgMove::Changed {
        old_pkg: old_pkg.to_owned(),
        new_pkg,
    }
}

fn java_dotted_name(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    let mut parts = Vec::new();
    fn collect(node: tree_sitter::Node<'_>, text: &str, out: &mut Vec<String>) -> bool {
        match node.kind() {
            "identifier" | "type_identifier" => {
                let s = node_text(node, text);
                if s.is_empty() {
                    return false;
                }
                out.push(s.to_owned());
                true
            }
            "scoped_identifier" => {
                let Some(scope) = node.child_by_field_name("scope") else {
                    return false;
                };
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                collect(scope, text, out) && collect(name, text, out)
            }
            "scoped_type_identifier" => {
                let mut cursor = node.walk();
                let mut any = false;
                for child in node.named_children(&mut cursor) {
                    if matches!(
                        child.kind(),
                        "identifier"
                            | "type_identifier"
                            | "scoped_identifier"
                            | "scoped_type_identifier"
                    ) {
                        if !collect(child, text, out) {
                            return false;
                        }
                        any = true;
                    }
                }
                any
            }
            _ => false,
        }
    }
    collect(node, text, &mut parts).then(|| parts.join("."))
}

struct JavaImport {
    is_static: bool,
    is_wildcard: bool,
    fqn: String,
    range: Range<usize>,
    line: usize,
}

enum JavaReflection {
    Literal { line: usize, value: String },
    Dynamic { line: usize, raw: String },
}

struct JavaInfo {
    package: Option<(String, Range<usize>)>,
    top_types: Vec<String>,
    imports: Vec<JavaImport>,
    reflections: Vec<JavaReflection>,
    fqn_refs: Vec<(usize, String)>,
    tree: tree_sitter::Tree,
}

fn java_string_literal_value(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    if node.kind() != "string_literal" {
        return None;
    }
    let raw = node_text(node, text);
    if raw.starts_with("\"\"\"") || raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if matches!(child.kind(), "escape_sequence" | "string_interpolation") {
            return None;
        }
    }
    Some(raw[1..raw.len() - 1].to_owned())
}

fn parse_java_info(text: &str) -> Option<JavaInfo> {
    let tree = parse_tree(Grammar::Java, text)?;
    let mut package = None;
    let mut top_types = Vec::new();
    let mut imports = Vec::new();
    let mut reflections = Vec::new();
    let mut fqn_refs = Vec::new();

    {
        let root = tree.root_node();
        let mut rcur = root.walk();
        for child in root.named_children(&mut rcur) {
            match child.kind() {
                "package_declaration" if package.is_none() => {
                    let mut cur = child.walk();
                    if let Some(name_node) = child
                        .named_children(&mut cur)
                        .find(|n| matches!(n.kind(), "scoped_identifier" | "identifier"))
                        && let Some(fqn) = java_dotted_name(name_node, text)
                    {
                        package = Some((fqn, name_node.byte_range()));
                    }
                }
                "import_declaration" => {
                    let mut is_static = false;
                    let mut is_wildcard = false;
                    let mut name_node = None;
                    for i in 0..child.child_count() {
                        let Some(part) = child.child(i as u32) else {
                            continue;
                        };
                        match part.kind() {
                            "static" => is_static = true,
                            "asterisk" => is_wildcard = true,
                            "scoped_identifier" | "identifier" => name_node = Some(part),
                            _ => {}
                        }
                    }
                    if let Some(name_node) = name_node
                        && let Some(fqn) = java_dotted_name(name_node, text)
                    {
                        let range = name_node.byte_range();
                        imports.push(JavaImport {
                            is_static,
                            is_wildcard,
                            fqn,
                            line: line_of(text, range.start),
                            range,
                        });
                    }
                }
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
                | "annotation_type_declaration" => {
                    if let Some(name) = child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_types.push(name.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    walk_tree(&tree, |node| {
        match node.kind() {
            "package_declaration" | "import_declaration" | "line_comment" | "block_comment" => {
                return false;
            }
            "method_invocation" => {
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, text) == "forName")
                    && node.child_by_field_name("object").is_some_and(|obj| {
                        let o = node_text(obj, text);
                        o == "Class" || o == "java.lang.Class"
                    })
                    && let Some(arg0) = node
                        .child_by_field_name("arguments")
                        .and_then(|args| args.named_child(0))
                {
                    let line = line_of(text, arg0.start_byte());
                    if let Some(value) = java_string_literal_value(arg0, text) {
                        reflections.push(JavaReflection::Literal { line, value });
                    } else {
                        reflections.push(JavaReflection::Dynamic {
                            line,
                            raw: node_text(node, text).to_owned(),
                        });
                    }
                }
            }
            "scoped_identifier" | "scoped_type_identifier" => {
                let parent_is_scoped = node.parent().is_some_and(|p| {
                    matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier")
                });
                if !parent_is_scoped && let Some(fqn) = java_dotted_name(node, text) {
                    fqn_refs.push((line_of(text, node.start_byte()), fqn));
                }
            }
            _ => {}
        }
        true
    });

    Some(JavaInfo {
        package,
        top_types,
        imports,
        reflections,
        fqn_refs,
        tree,
    })
}

fn java_unqualified_refs(
    info: &JavaInfo,
    text: &str,
    targets: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let explicitly_imported: BTreeSet<String> = info
        .imports
        .iter()
        .filter(|imp| !imp.is_static && !imp.is_wildcard)
        .filter_map(|imp| imp.fqn.rsplit_once('.').map(|(_, name)| name.to_owned()))
        .collect();
    let mut found = BTreeMap::new();
    walk_tree(&info.tree, |node| {
        let kind = node.kind();
        if matches!(
            kind,
            "package_declaration"
                | "import_declaration"
                | "line_comment"
                | "block_comment"
                | "string_literal"
                | "character_literal"
        ) {
            return false;
        }
        if matches!(kind, "identifier" | "type_identifier") {
            let name = node_text(node, text);
            if targets.contains(name)
                && !explicitly_imported.contains(name)
                && !found.contains_key(name)
            {
                let parent = node.parent();
                let is_member_rhs = parent.is_some_and(|p| match p.kind() {
                    "field_access" => p.child_by_field_name("field") == Some(node),
                    "method_invocation" => {
                        p.child_by_field_name("name") == Some(node)
                            && p.child_by_field_name("object").is_some()
                    }
                    "scoped_identifier" => p.child_by_field_name("name") == Some(node),
                    "scoped_type_identifier" => p.named_child(0) != Some(node),
                    _ => false,
                });
                if !is_member_rhs {
                    found.insert(name.to_owned(), line_of(text, node.start_byte()));
                }
            }
        }
        true
    });
    found
}

fn kotlin_dotted_name(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    if node.kind() != "qualified_identifier" {
        return None;
    }
    let mut parts = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "identifier" {
            let s = node_text(child, text);
            if s.is_empty() {
                return None;
            }
            parts.push(s.to_owned());
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

struct KotlinDecl {
    name: String,
    is_type: bool,
}

struct KotlinImport {
    is_wildcard: bool,
    fqn: String,
    range: Range<usize>,
    line: usize,
}

struct KotlinInfo {
    package: Option<(String, Range<usize>)>,
    top_decls: Vec<KotlinDecl>,
    imports: Vec<KotlinImport>,
    fqn_refs: Vec<(usize, String)>,
    tree: tree_sitter::Tree,
}

fn parse_kotlin_info(text: &str) -> Option<KotlinInfo> {
    let tree = parse_tree(Grammar::Kotlin, text)?;
    let mut package = None;
    let mut top_decls = Vec::new();
    let mut imports = Vec::new();
    let mut fqn_refs = Vec::new();

    {
        let root = tree.root_node();
        let mut rcur = root.walk();
        for child in root.named_children(&mut rcur) {
            match child.kind() {
                "package_header" if package.is_none() => {
                    let mut cur = child.walk();
                    if let Some(qid) = child
                        .named_children(&mut cur)
                        .find(|n| n.kind() == "qualified_identifier")
                        && let Some(fqn) = kotlin_dotted_name(qid, text)
                    {
                        package = Some((fqn, qid.byte_range()));
                    }
                }
                "import" => {
                    let mut is_wildcard = false;
                    let mut qid = None;
                    for i in 0..child.child_count() {
                        let Some(part) = child.child(i as u32) else {
                            continue;
                        };
                        if part.kind() == "*" {
                            is_wildcard = true;
                        } else if part.kind() == "qualified_identifier" {
                            qid = Some(part);
                        }
                    }
                    if let Some(qid) = qid
                        && let Some(fqn) = kotlin_dotted_name(qid, text)
                    {
                        let range = qid.byte_range();
                        imports.push(KotlinImport {
                            is_wildcard,
                            fqn,
                            line: line_of(text, range.start),
                            range,
                        });
                    }
                }
                "class_declaration" | "object_declaration" => {
                    if let Some(name) = child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_decls.push(KotlinDecl {
                            name: name.to_owned(),
                            is_type: true,
                        });
                    }
                }
                "type_alias" => {
                    if let Some(name) = child
                        .child_by_field_name("type")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_decls.push(KotlinDecl {
                            name: name.to_owned(),
                            is_type: true,
                        });
                    }
                }
                "function_declaration" => {
                    if let Some(name) = child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_decls.push(KotlinDecl {
                            name: name.to_owned(),
                            is_type: false,
                        });
                    }
                }
                "property_declaration" => {
                    let mut cur = child.walk();
                    for sub in child.named_children(&mut cur) {
                        if sub.kind() == "variable_declaration"
                            && let Some(id) = sub
                                .named_child(0)
                                .filter(|n| n.kind() == "identifier")
                                .map(|n| node_text(n, text))
                                .filter(|s| !s.is_empty())
                        {
                            top_decls.push(KotlinDecl {
                                name: id.to_owned(),
                                is_type: false,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    walk_tree(&tree, |node| {
        let kind = node.kind();
        if matches!(
            kind,
            "package_header"
                | "import"
                | "line_comment"
                | "multiline_comment"
                | "string_literal"
                | "character_literal"
        ) {
            return false;
        }
        if matches!(kind, "navigation_expression" | "user_type") {
            let parent_same = node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "navigation_expression" | "user_type"));
            if !parent_same {
                let raw = node_text(node, text);
                if raw.contains('.') {
                    let clean: String = raw
                        .chars()
                        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                        .collect();
                    if clean.contains('.') {
                        fqn_refs.push((line_of(text, node.start_byte()), clean));
                    }
                }
            }
        }
        true
    });

    Some(KotlinInfo {
        package,
        top_decls,
        imports,
        fqn_refs,
        tree,
    })
}

fn kotlin_unqualified_refs(
    info: &KotlinInfo,
    text: &str,
    targets: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let explicitly_imported: BTreeSet<String> = info
        .imports
        .iter()
        .filter(|imp| !imp.is_wildcard)
        .filter_map(|imp| imp.fqn.rsplit_once('.').map(|(_, name)| name.to_owned()))
        .collect();
    let mut found = BTreeMap::new();
    walk_tree(&info.tree, |node| {
        let kind = node.kind();
        if matches!(
            kind,
            "package_header"
                | "import"
                | "line_comment"
                | "multiline_comment"
                | "string_literal"
                | "character_literal"
        ) {
            return false;
        }
        if kind == "identifier" {
            let name = node_text(node, text);
            if targets.contains(name)
                && !explicitly_imported.contains(name)
                && !found.contains_key(name)
            {
                let parent = node.parent();
                let is_member_rhs = parent.is_some_and(|p| match p.kind() {
                    "navigation_suffix" => true,
                    "navigation_expression" => p.named_child(0) != Some(node),
                    "value_argument" => p.child_by_field_name("name") == Some(node),
                    _ => false,
                });
                if !is_member_rhs {
                    found.insert(name.to_owned(), line_of(text, node.start_byte()));
                }
            }
        }
        true
    });
    found
}

fn jvm_rewrite_fqn(
    fqn: &str,
    old_pkg: &str,
    new_pkg: &str,
    syms: &BTreeSet<String>,
    allow_nested: bool,
) -> Option<String> {
    let rest = fqn.strip_prefix(&format!("{old_pkg}."))?;
    let head = rest.split('.').next()?;
    if !syms.contains(head) {
        return None;
    }
    if !allow_nested && rest.contains('.') {
        return None;
    }
    Some(format!("{new_pkg}.{rest}"))
}

impl Planner<'_> {
    /// Plans a Java `.java` file move: rewrites the moved file's `package`
    /// declaration and exact `import` / `import static` statements across Java
    /// (and Kotlin) files when unambiguously resolved, and lists wildcard
    /// imports, same-package implicit references, and `Class.forName`
    /// reflection under `needs_manual_review`.
    fn plan_java(&mut self) -> bool {
        let Some(old_source) = self.read(&self.old) else {
            return false;
        };
        let Some(old_info) = parse_java_info(&old_source.text) else {
            self.notes.push(
                "Java grammar is not enabled in this build, so package and imports were not rewritten"
                    .to_owned(),
            );
            return false;
        };

        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let old_stem = file_name(&self.old)
            .strip_suffix(".java")
            .unwrap_or(file_name(&self.old))
            .to_owned();
        let new_stem = file_name(&self.new)
            .strip_suffix(".java")
            .unwrap_or(file_name(&self.new))
            .to_owned();
        let stem_changed = old_stem != new_stem;

        let old_pkg_decl = old_info.package.clone();
        let pkg_move = jvm_derive_new_package(
            &old_dir,
            &new_dir,
            old_pkg_decl.as_ref().map(|(p, _)| p.as_str()),
            false,
        );

        if stem_changed && old_info.top_types.iter().any(|t| t == &old_stem) {
            self.flag(
                &self.old.clone(),
                1,
                &old_stem,
                format!(
                    "filename changed from {old_stem}.java to {new_stem}.java, but type `{old_stem}` was not renamed; rename the class or use `justless rename`"
                ),
            );
        }

        let (old_pkg, new_pkg) = match pkg_move {
            JvmPkgMove::Unchanged => return true,
            JvmPkgMove::Changed { old_pkg, new_pkg } => (old_pkg, new_pkg),
            JvmPkgMove::InvalidNewPkg { old_pkg, reason } => {
                let line = old_pkg_decl
                    .as_ref()
                    .map_or(1, |(_, r)| line_of(&old_source.text, r.start));
                self.flag(&self.old.clone(), line, &old_pkg, reason);
                return true;
            }
            JvmPkgMove::ToDefaultPkg { old_pkg } => {
                let line = old_pkg_decl
                    .as_ref()
                    .map_or(1, |(_, r)| line_of(&old_source.text, r.start));
                self.flag(
                    &self.old.clone(),
                    line,
                    &old_pkg,
                    "moving into the unnamed default package removes the package declaration; update package and imports manually",
                );
                return true;
            }
            JvmPkgMove::FromDefaultPkg { new_pkg } => {
                self.flag(
                    &self.old.clone(),
                    1,
                    &new_pkg,
                    format!(
                        "moved file has no package declaration; add `package {new_pkg};` and update callers manually"
                    ),
                );
                return true;
            }
            JvmPkgMove::Unknown => return true,
        };

        if let Some((_, pkg_range)) = old_pkg_decl {
            self.edit(&old_source, pkg_range, new_pkg.clone());
        }

        let mut moved_types: BTreeSet<String> = old_info.top_types.iter().cloned().collect();
        if moved_types.is_empty() && jvm_identifier(&old_stem, false) {
            moved_types.insert(old_stem.clone());
        }

        let java_files = self.files_of(Family::Java);
        let kotlin_files = self.files_of(Family::Kotlin);

        // Scan other Java files once to collect sibling types in `old_pkg`
        // (for ambiguity detection and outbound same-package checks) and all
        // inbound imports/reflection/same-package references.
        let mut parsed_java: Vec<(Source, JavaInfo)> = Vec::new();
        let mut sibling_old_pkg_types: BTreeSet<String> = BTreeSet::new();
        let mut ambiguous_types: BTreeSet<String> = BTreeSet::new();

        for file in java_files {
            if file == self.old {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_java_info(&source.text) else {
                continue;
            };
            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str()) {
                for ty in &info.top_types {
                    if moved_types.contains(ty) {
                        ambiguous_types.insert(ty.clone());
                    } else {
                        sibling_old_pkg_types.insert(ty.clone());
                    }
                }
            }
            parsed_java.push((source, info));
        }

        let mut parsed_kotlin: Vec<(Source, KotlinInfo)> = Vec::new();
        for file in kotlin_files {
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_kotlin_info(&source.text) else {
                continue;
            };
            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str()) {
                for decl in &info.top_decls {
                    if moved_types.contains(&decl.name) {
                        ambiguous_types.insert(decl.name.clone());
                    } else {
                        sibling_old_pkg_types.insert(decl.name.clone());
                    }
                }
            }
            parsed_kotlin.push((source, info));
        }

        let unambiguous_types: BTreeSet<String> = if stem_changed {
            BTreeSet::new()
        } else {
            moved_types.difference(&ambiguous_types).cloned().collect()
        };
        let moved_list: String = moved_types.iter().cloned().collect::<Vec<_>>().join(", ");

        // Outbound same-package implicit references inside the moved file.
        if !sibling_old_pkg_types.is_empty() {
            let refs = java_unqualified_refs(&old_info, &old_source.text, &sibling_old_pkg_types);
            for (sibling, line) in refs {
                self.flag(
                    &self.old.clone(),
                    line,
                    &sibling,
                    format!(
                        "moved file implicitly referenced same-package type `{sibling}` from `{old_pkg}`; add `import {old_pkg}.{sibling};`"
                    ),
                );
            }
        }

        // Inbound Java imports, reflection, inline FQN, and same-package refs.
        for (source, info) in &parsed_java {
            for imp in &info.imports {
                if !imp.is_static && imp.is_wildcard {
                    if imp.fqn == old_pkg {
                        self.flag(
                            &source.path,
                            imp.line,
                            &format!("{}.*", imp.fqn),
                            format!(
                                "wildcard import from `{old_pkg}` may rely on moved type(s) ({moved_list}); update to `{new_pkg}` manually if used"
                            ),
                        );
                    }
                    continue;
                }
                if let Some(rewritten) =
                    jvm_rewrite_fqn(&imp.fqn, &old_pkg, &new_pkg, &unambiguous_types, true)
                {
                    // Static non-wildcard must name a member on the class (`old_pkg.Class.member`).
                    let is_valid_static_member = !imp.is_static
                        || imp.is_wildcard
                        || imp
                            .fqn
                            .strip_prefix(&format!("{old_pkg}."))
                            .is_some_and(|rest| rest.contains('.'));
                    if is_valid_static_member {
                        self.edit(source, imp.range.clone(), rewritten);
                    }
                } else if jvm_rewrite_fqn(&imp.fqn, &old_pkg, &new_pkg, &moved_types, true)
                    .is_some()
                {
                    let reason = if stem_changed {
                        format!(
                            "filename changed from {old_stem}.java to {new_stem}.java; import `{}` not rewritten automatically",
                            imp.fqn
                        )
                    } else {
                        format!(
                            "ambiguous type in `{old_pkg}`; import `{}` was not rewritten",
                            imp.fqn
                        )
                    };
                    self.flag(&source.path, imp.line, &imp.fqn, reason);
                }
            }

            for refl in &info.reflections {
                match refl {
                    JavaReflection::Literal { line, value } => {
                        let matches_moved = moved_types.iter().any(|ty| {
                            let full = format!("{old_pkg}.{ty}");
                            value == &full || value.starts_with(&format!("{full}$"))
                        });
                        if matches_moved {
                            self.flag(
                                &source.path,
                                *line,
                                value,
                                format!(
                                    "Class.forName reflection string names moved class in `{old_pkg}`; update to `{new_pkg}` manually"
                                ),
                            );
                        }
                    }
                    JavaReflection::Dynamic { line, raw } => {
                        if raw.contains(&old_pkg) || moved_types.iter().any(|ty| raw.contains(ty)) {
                            self.flag(
                                &source.path,
                                *line,
                                raw,
                                "dynamic Class.forName expression may load the moved class; review manually",
                            );
                        }
                    }
                }
            }

            for (line, fqn) in &info.fqn_refs {
                if jvm_rewrite_fqn(fqn, &old_pkg, &new_pkg, &moved_types, true).is_some() {
                    self.flag(
                        &source.path,
                        *line,
                        fqn,
                        format!(
                            "fully-qualified reference `{fqn}` crosses package move `{old_pkg}` -> `{new_pkg}`; update manually"
                        ),
                    );
                }
            }

            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str()) {
                let refs = java_unqualified_refs(info, &source.text, &moved_types);
                for (ty, line) in refs {
                    self.flag(
                        &source.path,
                        line,
                        &ty,
                        format!(
                            "same-package reference to `{ty}` crosses package move `{old_pkg}` -> `{new_pkg}`; add `import {new_pkg}.{ty};`"
                        ),
                    );
                }
            }
        }

        // Cross-JVM: Kotlin files importing or implicitly referencing the moved Java class.
        self.plan_jvm_kotlin_inbound(
            &parsed_kotlin,
            &old_pkg,
            &new_pkg,
            &moved_types,
            &unambiguous_types,
            &moved_list,
        );
        true
    }

    /// Plans a Kotlin `.kt`/`.kts` file move: rewrites the moved file's
    /// `package` header and exact `import` statements across Kotlin (and Java)
    /// files when unambiguously resolved, and reports wildcard imports and
    /// same-package cross-package calls under `needs_manual_review`.
    fn plan_kotlin(&mut self) -> bool {
        let Some(old_source) = self.read(&self.old) else {
            return false;
        };
        let Some(old_info) = parse_kotlin_info(&old_source.text) else {
            self.notes.push(
                "Kotlin grammar is not enabled in this build, so package and imports were not rewritten"
                    .to_owned(),
            );
            return false;
        };

        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let old_pkg_decl = old_info.package.clone();
        let pkg_move = jvm_derive_new_package(
            &old_dir,
            &new_dir,
            old_pkg_decl.as_ref().map(|(p, _)| p.as_str()),
            true,
        );

        let (old_pkg, new_pkg) = match pkg_move {
            JvmPkgMove::Unchanged => return true,
            JvmPkgMove::Changed { old_pkg, new_pkg } => (old_pkg, new_pkg),
            JvmPkgMove::InvalidNewPkg { old_pkg, reason } => {
                let line = old_pkg_decl
                    .as_ref()
                    .map_or(1, |(_, r)| line_of(&old_source.text, r.start));
                self.flag(&self.old.clone(), line, &old_pkg, reason);
                return true;
            }
            JvmPkgMove::ToDefaultPkg { old_pkg } => {
                let line = old_pkg_decl
                    .as_ref()
                    .map_or(1, |(_, r)| line_of(&old_source.text, r.start));
                self.flag(
                    &self.old.clone(),
                    line,
                    &old_pkg,
                    "moving into the unnamed default package removes the package header; update package and imports manually",
                );
                return true;
            }
            JvmPkgMove::FromDefaultPkg { new_pkg } => {
                self.flag(
                    &self.old.clone(),
                    1,
                    &new_pkg,
                    format!(
                        "moved file has no package header; add `package {new_pkg}` and update callers manually"
                    ),
                );
                return true;
            }
            JvmPkgMove::Unknown => return true,
        };

        if let Some((_, pkg_range)) = old_pkg_decl {
            self.edit(&old_source, pkg_range, new_pkg.clone());
        }

        let moved_syms: BTreeSet<String> =
            old_info.top_decls.iter().map(|d| d.name.clone()).collect();
        let moved_types: BTreeSet<String> = old_info
            .top_decls
            .iter()
            .filter(|d| d.is_type)
            .map(|d| d.name.clone())
            .collect();
        let old_stem = file_name(&self.old)
            .strip_suffix(".kt")
            .or_else(|| file_name(&self.old).strip_suffix(".kts"))
            .unwrap_or(file_name(&self.old))
            .to_owned();
        let facade_name = format!("{old_stem}Kt");

        let kotlin_files = self.files_of(Family::Kotlin);
        let java_files = self.files_of(Family::Java);

        let mut parsed_kotlin: Vec<(Source, KotlinInfo)> = Vec::new();
        let mut sibling_old_pkg_syms: BTreeSet<String> = BTreeSet::new();
        let mut ambiguous_syms: BTreeSet<String> = BTreeSet::new();

        for file in kotlin_files {
            if file == self.old {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_kotlin_info(&source.text) else {
                continue;
            };
            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str()) {
                for decl in &info.top_decls {
                    if moved_syms.contains(&decl.name) {
                        ambiguous_syms.insert(decl.name.clone());
                    } else {
                        sibling_old_pkg_syms.insert(decl.name.clone());
                    }
                }
            }
            parsed_kotlin.push((source, info));
        }

        let mut parsed_java: Vec<(Source, JavaInfo)> = Vec::new();
        for file in java_files {
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_java_info(&source.text) else {
                continue;
            };
            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str()) {
                for ty in &info.top_types {
                    if moved_syms.contains(ty) {
                        ambiguous_syms.insert(ty.clone());
                    } else {
                        sibling_old_pkg_syms.insert(ty.clone());
                    }
                }
            }
            parsed_java.push((source, info));
        }

        let unambiguous_syms: BTreeSet<String> =
            moved_syms.difference(&ambiguous_syms).cloned().collect();
        let unambiguous_types: BTreeSet<String> =
            moved_types.difference(&ambiguous_syms).cloned().collect();
        let moved_list: String = moved_syms.iter().cloned().collect::<Vec<_>>().join(", ");

        // Outbound same-package implicit references inside the moved Kotlin file.
        if !sibling_old_pkg_syms.is_empty() {
            let refs = kotlin_unqualified_refs(&old_info, &old_source.text, &sibling_old_pkg_syms);
            for (sibling, line) in refs {
                self.flag(
                    &self.old.clone(),
                    line,
                    &sibling,
                    format!(
                        "moved file implicitly referenced same-package declaration `{sibling}` from `{old_pkg}`; add `import {old_pkg}.{sibling}`"
                    ),
                );
            }
        }

        self.plan_jvm_kotlin_inbound(
            &parsed_kotlin,
            &old_pkg,
            &new_pkg,
            &moved_syms,
            &unambiguous_syms,
            &moved_list,
        );

        // Cross-JVM: Java files importing moved Kotlin classes or `*Kt` file facade.
        for (source, info) in &parsed_java {
            for imp in &info.imports {
                if !imp.is_static && imp.is_wildcard {
                    if imp.fqn == old_pkg {
                        self.flag(
                            &source.path,
                            imp.line,
                            &format!("{}.*", imp.fqn),
                            format!(
                                "wildcard import from `{old_pkg}` may rely on moved Kotlin declaration(s) ({moved_list}); review manually"
                            ),
                        );
                    }
                    continue;
                }
                if let Some(rewritten) =
                    jvm_rewrite_fqn(&imp.fqn, &old_pkg, &new_pkg, &unambiguous_types, true)
                {
                    self.edit(source, imp.range.clone(), rewritten);
                } else if imp.fqn == format!("{old_pkg}.{facade_name}")
                    || imp.fqn.starts_with(&format!("{old_pkg}.{facade_name}."))
                {
                    self.flag(
                        &source.path,
                        imp.line,
                        &imp.fqn,
                        format!(
                            "Java import references Kotlin file facade `{facade_name}` from `{old_pkg}`; update manually"
                        ),
                    );
                }
            }
            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg.as_str())
                && !moved_types.is_empty()
            {
                let refs = java_unqualified_refs(info, &source.text, &moved_types);
                for (ty, line) in refs {
                    self.flag(
                        &source.path,
                        line,
                        &ty,
                        format!(
                            "same-package Java reference to `{ty}` crosses Kotlin package move `{old_pkg}` -> `{new_pkg}`; add `import {new_pkg}.{ty};`"
                        ),
                    );
                }
            }
        }
        true
    }

    fn plan_jvm_kotlin_inbound(
        &mut self,
        parsed_kotlin: &[(Source, KotlinInfo)],
        old_pkg: &str,
        new_pkg: &str,
        moved_syms: &BTreeSet<String>,
        unambiguous_syms: &BTreeSet<String>,
        moved_list: &str,
    ) {
        for (source, info) in parsed_kotlin {
            for imp in &info.imports {
                if imp.is_wildcard {
                    if imp.fqn == old_pkg {
                        self.flag(
                            &source.path,
                            imp.line,
                            &format!("{}.*", imp.fqn),
                            format!(
                                "wildcard import `import {old_pkg}.*` may rely on moved declaration(s) ({moved_list}); update to `{new_pkg}` manually if used"
                            ),
                        );
                    } else if let Some(rewritten) =
                        jvm_rewrite_fqn(&imp.fqn, old_pkg, new_pkg, unambiguous_syms, true)
                    {
                        self.edit(source, imp.range.clone(), rewritten);
                    }
                    continue;
                }
                if let Some(rewritten) =
                    jvm_rewrite_fqn(&imp.fqn, old_pkg, new_pkg, unambiguous_syms, true)
                {
                    self.edit(source, imp.range.clone(), rewritten);
                } else if jvm_rewrite_fqn(&imp.fqn, old_pkg, new_pkg, moved_syms, true).is_some() {
                    self.flag(
                        &source.path,
                        imp.line,
                        &imp.fqn,
                        format!(
                            "ambiguous declaration in `{old_pkg}`; import `{}` was not rewritten",
                            imp.fqn
                        ),
                    );
                }
            }

            for (line, fqn) in &info.fqn_refs {
                if jvm_rewrite_fqn(fqn, old_pkg, new_pkg, moved_syms, true).is_some() {
                    self.flag(
                        &source.path,
                        *line,
                        fqn,
                        format!(
                            "fully-qualified reference `{fqn}` crosses package move `{old_pkg}` -> `{new_pkg}`; update manually"
                        ),
                    );
                }
            }

            if info.package.as_ref().map(|(p, _)| p.as_str()) == Some(old_pkg)
                && !moved_syms.is_empty()
            {
                let refs = kotlin_unqualified_refs(info, &source.text, moved_syms);
                for (sym, line) in refs {
                    self.flag(
                        &source.path,
                        line,
                        &sym,
                        format!(
                            "same-package reference to `{sym}` crosses package move `{old_pkg}` -> `{new_pkg}`; add `import {new_pkg}.{sym}`"
                        ),
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Ruby
// ---------------------------------------------------------------------------

enum RubyLoad {
    RequireRelativeStatic {
        content: Range<usize>,
        value: String,
    },
    RequireRelativeDynamic {
        start: usize,
        raw: String,
    },
    RequireStatic {
        start: usize,
        value: String,
    },
    RequireDynamic {
        start: usize,
        raw: String,
    },
    AutoloadStatic {
        start: usize,
        value: String,
    },
    AutoloadDynamic {
        start: usize,
        raw: String,
    },
}

fn ruby_static_string(node: tree_sitter::Node<'_>, text: &str) -> Option<(Range<usize>, String)> {
    if node.kind() != "string" {
        return None;
    }
    let range = node.byte_range();
    if range.len() < 2 {
        return None;
    }
    let bytes = text.as_bytes();
    let quote = bytes[range.start];
    if !matches!(quote, b'\'' | b'"') || bytes[range.end - 1] != quote {
        return None;
    }
    let mut has_dynamic = false;
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if matches!(cur.kind(), "interpolation" | "escape_sequence") {
            has_dynamic = true;
            break;
        }
        let mut cursor = cur.walk();
        for ch in cur.named_children(&mut cursor) {
            stack.push(ch);
        }
    }
    if has_dynamic {
        return None;
    }
    let content = range.start + 1..range.end - 1;
    Some((content.clone(), text[content].to_owned()))
}

fn ruby_loads(text: &str) -> Option<Vec<RubyLoad>> {
    let tree = parse_tree(Grammar::Ruby, text)?;
    let mut loads = Vec::new();
    walk_tree(&tree, |node| {
        if node.kind() == "comment" {
            return false;
        }
        if node.kind() == "call" {
            let receiver_ok = node
                .child_by_field_name("receiver")
                .is_none_or(|r| matches!(node_text(r, text), "Kernel" | "::Kernel" | "self"));
            if !receiver_ok {
                return true;
            }
            let Some(method) = node
                .child_by_field_name("method")
                .map(|m| node_text(m, text))
            else {
                return true;
            };
            let args = node.child_by_field_name("arguments");
            match method {
                "require_relative" => {
                    if let Some(arg0) = args.and_then(|a| a.named_child(0)) {
                        if let Some((content, value)) = ruby_static_string(arg0, text) {
                            loads.push(RubyLoad::RequireRelativeStatic { content, value });
                        } else {
                            loads.push(RubyLoad::RequireRelativeDynamic {
                                start: node.start_byte(),
                                raw: node_text(node, text).to_owned(),
                            });
                        }
                    }
                    return false;
                }
                "require" | "load" => {
                    if let Some(arg0) = args.and_then(|a| a.named_child(0)) {
                        if let Some((content, value)) = ruby_static_string(arg0, text) {
                            loads.push(RubyLoad::RequireStatic {
                                start: content.start,
                                value,
                            });
                        } else {
                            loads.push(RubyLoad::RequireDynamic {
                                start: node.start_byte(),
                                raw: node_text(node, text).to_owned(),
                            });
                        }
                    }
                    return false;
                }
                "autoload" => {
                    if let Some(arg1) = args.and_then(|a| a.named_child(1)) {
                        if let Some((content, value)) = ruby_static_string(arg1, text) {
                            loads.push(RubyLoad::AutoloadStatic {
                                start: content.start,
                                value,
                            });
                        } else {
                            loads.push(RubyLoad::AutoloadDynamic {
                                start: node.start_byte(),
                                raw: node_text(node, text).to_owned(),
                            });
                        }
                    }
                    return false;
                }
                _ => {}
            }
        }
        true
    });
    Some(loads)
}

fn ruby_resolve_relative(files: &BTreeSet<String>, dir: &str, spec: &str) -> Option<String> {
    if spec.is_empty() || spec.starts_with('/') {
        return None;
    }
    if spec.ends_with(".rb") {
        let candidate = join_relative(dir, spec)?;
        return files.contains(&candidate).then_some(candidate);
    }
    if let Some(with_rb) = join_relative(dir, &format!("{spec}.rb"))
        && files.contains(&with_rb)
    {
        return Some(with_rb);
    }
    let exact = join_relative(dir, spec)?;
    files.contains(&exact).then_some(exact)
}

fn ruby_load_path_matches(spec: &str, old_path: &str) -> bool {
    let spec_clean = spec.trim_start_matches("./").trim_end_matches(".rb");
    if spec_clean.is_empty() {
        return false;
    }
    let old_no_ext = old_path.strip_suffix(".rb").unwrap_or(old_path);
    old_no_ext == spec_clean || old_no_ext.ends_with(&format!("/{spec_clean}"))
}

impl Planner<'_> {
    /// Rewrites statically resolved Ruby `require_relative` paths (both inbound
    /// and outbound across directory moves) while preserving `.rb` and `./`
    /// style, and lists dynamic/interpolated `require_relative`, `require`, and
    /// `autoload` references under `needs_manual_review`.
    fn plan_ruby(&mut self) -> bool {
        let old_name = file_name(&self.old).to_owned();
        let old_stem = old_name.strip_suffix(".rb").unwrap_or(&old_name).to_owned();
        let mut parser_missing = false;

        for file in self.files_of(Family::Ruby) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            if !source.text.contains("require")
                && !source.text.contains("autoload")
                && !source.text.contains("load")
            {
                continue;
            }
            let Some(loads) = ruby_loads(&source.text) else {
                parser_missing = true;
                continue;
            };
            let before_dir = parent_dir(&file).to_owned();
            let after_dir = parent_dir(self.located(&file)).to_owned();

            for load in loads {
                match load {
                    RubyLoad::RequireRelativeStatic { content, value } => {
                        let line = line_of(&source.text, content.start);
                        let before_target =
                            ruby_resolve_relative(&self.before, &before_dir, &value);
                        let after_target = ruby_resolve_relative(&self.after, &after_dir, &value);
                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this require_relative resolves to {} instead of {target}; not rewritten",
                                            after_target.as_deref().unwrap_or("no file")
                                        ),
                                    );
                                    continue;
                                }
                                let keep_ext = value.ends_with(".rb");
                                let desired_spec_target = if keep_ext {
                                    desired.as_str()
                                } else {
                                    desired.strip_suffix(".rb").unwrap_or(desired.as_str())
                                };
                                let rewritten = relative_preserve_dot_slash(
                                    &after_dir,
                                    desired_spec_target,
                                    value.starts_with("./"),
                                );
                                let resolves =
                                    ruby_resolve_relative(&self.after, &after_dir, &rewritten)
                                        .as_deref()
                                        == Some(desired.as_str());
                                let printable = !rewritten.contains(['\'', '"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, content, rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "cannot express {desired} as a require_relative path from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this require_relative resolves to {}; check it",
                                            self.new
                                        ),
                                    );
                                } else if ruby_load_path_matches(&value, &self.old) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        "require_relative path did not resolve before the move; not rewritten",
                                    );
                                }
                            }
                        }
                    }
                    RubyLoad::RequireRelativeDynamic { start, raw } => {
                        self.flag(
                            &file,
                            line_of(&source.text, start),
                            &raw,
                            "dynamic or interpolated require_relative cannot be statically resolved; check if it references the moved file",
                        );
                    }
                    RubyLoad::RequireStatic { start, value } => {
                        if ruby_load_path_matches(&value, &self.old) {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                &value,
                                format!(
                                    "require uses $LOAD_PATH and is not rewritten; check if `{value}` loads `{}`",
                                    self.old
                                ),
                            );
                        }
                    }
                    RubyLoad::RequireDynamic { start, raw } => {
                        let mentions = raw.contains(&old_stem)
                            || raw.contains(&old_name)
                            || (file == self.old && before_dir != after_dir)
                            || raw.contains("__FILE__")
                            || raw.contains("__dir__");
                        if mentions {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                &raw,
                                "dynamic require expression cannot be statically resolved; check if it references the moved file",
                            );
                        }
                    }
                    RubyLoad::AutoloadStatic { start, value } => {
                        if ruby_load_path_matches(&value, &self.old) {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                &value,
                                format!(
                                    "autoload uses $LOAD_PATH and is not rewritten; check if `{value}` loads `{}`",
                                    self.old
                                ),
                            );
                        }
                    }
                    RubyLoad::AutoloadDynamic { start, raw } => {
                        if raw.contains(&old_stem)
                            || raw.contains(&old_name)
                            || (file == self.old && before_dir != after_dir)
                        {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                &raw,
                                "dynamic autoload expression cannot be statically resolved; check if it references the moved file",
                            );
                        }
                    }
                }
            }
        }
        if parser_missing {
            self.notes.push(
                "Ruby grammar is not enabled in this build, so require_relative paths were not rewritten"
                    .to_owned(),
            );
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// PHP
// ---------------------------------------------------------------------------

enum PhpInclude {
    RelativeString {
        content: Range<usize>,
        value: String,
        escaped: bool,
    },
    DirConcat {
        content: Range<usize>,
        value: String,
        escaped: bool,
    },
    Dynamic {
        start: usize,
        raw: String,
    },
}

struct PhpUseRef {
    line: usize,
    fqn: String,
}

struct PhpInfo {
    includes: Vec<PhpInclude>,
    namespaces: Vec<(usize, String)>,
    top_types: Vec<String>,
    uses: Vec<PhpUseRef>,
}

fn php_unwrap_parens(mut node: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = node.named_child(0) else {
            break;
        };
        node = inner;
    }
    node
}

fn php_static_string(
    node: tree_sitter::Node<'_>,
    text: &str,
) -> Option<(Range<usize>, String, bool)> {
    let range = node.byte_range();
    let raw = text.get(range.clone())?;
    match node.kind() {
        "string" => {
            let offset = usize::from(raw.starts_with(['b', 'B']));
            if raw.len() < offset + 2
                || raw.as_bytes()[offset] != b'\''
                || raw.as_bytes()[raw.len() - 1] != b'\''
            {
                return None;
            }
            let mut escaped = false;
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "escape_sequence" {
                    escaped = true;
                }
            }
            let content = range.start + offset + 1..range.end - 1;
            Some((content.clone(), text[content].to_owned(), escaped))
        }
        "encapsed_string" => {
            let offset = usize::from(raw.starts_with(['b', 'B']));
            if raw.len() < offset + 2
                || raw.as_bytes()[offset] != b'"'
                || raw.as_bytes()[raw.len() - 1] != b'"'
            {
                return None;
            }
            let mut escaped = false;
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                match ch.kind() {
                    "string_content" => {}
                    "escape_sequence" => escaped = true,
                    _ => return None,
                }
            }
            let content = range.start + offset + 1..range.end - 1;
            Some((content.clone(), text[content].to_owned(), escaped))
        }
        _ => None,
    }
}

fn php_is_dir_expr(node: tree_sitter::Node<'_>, text: &str) -> bool {
    let node = php_unwrap_parens(node);
    if node.kind() == "name" && node_text(node, text).eq_ignore_ascii_case("__DIR__") {
        return true;
    }
    if node.kind() == "function_call_expression"
        && node
            .child_by_field_name("function")
            .is_some_and(|f| node_text(f, text).eq_ignore_ascii_case("dirname"))
        && let Some(args) = node.child_by_field_name("arguments")
        && args.named_child_count() == 1
        && let Some(arg0) = args.named_child(0)
    {
        let inner = if arg0.kind() == "argument" {
            arg0.named_child(0)
        } else {
            Some(arg0)
        };
        if let Some(inner) = inner {
            let inner = php_unwrap_parens(inner);
            return inner.kind() == "name"
                && node_text(inner, text).eq_ignore_ascii_case("__FILE__");
        }
    }
    false
}

fn php_use_clause_target(clause: tree_sitter::Node<'_>, text: &str) -> Option<(usize, String)> {
    let mut cursor = clause.walk();
    let alias = clause.child_by_field_name("alias");
    for ch in clause.named_children(&mut cursor) {
        if Some(ch) == alias {
            continue;
        }
        if matches!(ch.kind(), "name" | "qualified_name") {
            let raw = node_text(ch, text).trim_start_matches('\\');
            if !raw.is_empty() {
                return Some((line_of(text, ch.start_byte()), raw.to_owned()));
            }
        }
    }
    None
}

fn parse_php_info(text: &str) -> Option<PhpInfo> {
    let tree = parse_tree(Grammar::Php, text)?;
    let mut includes = Vec::new();
    let mut namespaces = Vec::new();
    let mut top_types = Vec::new();
    let mut uses = Vec::new();

    walk_tree(&tree, |node| {
        match node.kind() {
            "comment" => return false,
            "include_expression"
            | "include_once_expression"
            | "require_expression"
            | "require_once_expression" => {
                if let Some(arg) = node.named_child(0) {
                    let expr = php_unwrap_parens(arg);
                    if let Some((content, value, escaped)) = php_static_string(expr, text) {
                        includes.push(PhpInclude::RelativeString {
                            content,
                            value,
                            escaped,
                        });
                    } else if expr.kind() == "binary_expression"
                        && expr
                            .child_by_field_name("operator")
                            .is_some_and(|op| node_text(op, text) == ".")
                        && expr
                            .child_by_field_name("left")
                            .is_some_and(|left| php_is_dir_expr(left, text))
                        && let Some(right) = expr.child_by_field_name("right")
                        && let Some((content, value, escaped)) =
                            php_static_string(php_unwrap_parens(right), text)
                        && value.starts_with('/')
                    {
                        includes.push(PhpInclude::DirConcat {
                            content,
                            value,
                            escaped,
                        });
                    } else {
                        includes.push(PhpInclude::Dynamic {
                            start: node.start_byte(),
                            raw: node_text(node, text).to_owned(),
                        });
                    }
                }
                return false;
            }
            "namespace_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let ns = node_text(name, text).trim_start_matches('\\');
                    if !ns.is_empty() {
                        namespaces.push((line_of(text, name.start_byte()), ns.to_owned()));
                    }
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, text))
                    .filter(|s| !s.is_empty())
                {
                    top_types.push(name.to_owned());
                }
            }
            "namespace_use_declaration" => {
                if let Some(group) = node.child_by_field_name("body") {
                    let mut cursor = node.walk();
                    let prefix = node
                        .named_children(&mut cursor)
                        .find(|c| c.kind() == "namespace_name")
                        .map(|n| node_text(n, text).trim_start_matches('\\').to_owned())
                        .unwrap_or_default();
                    let mut gcur = group.walk();
                    for clause in group.named_children(&mut gcur) {
                        if clause.kind() == "namespace_use_clause"
                            && let Some((line, tail)) = php_use_clause_target(clause, text)
                        {
                            let fqn = if prefix.is_empty() {
                                tail
                            } else {
                                format!("{prefix}\\{tail}")
                            };
                            uses.push(PhpUseRef { line, fqn });
                        }
                    }
                } else {
                    let mut cursor = node.walk();
                    for clause in node.named_children(&mut cursor) {
                        if clause.kind() == "namespace_use_clause"
                            && let Some((line, fqn)) = php_use_clause_target(clause, text)
                        {
                            uses.push(PhpUseRef { line, fqn });
                        }
                    }
                }
                return false;
            }
            _ => {}
        }
        true
    });

    Some(PhpInfo {
        includes,
        namespaces,
        top_types,
        uses,
    })
}

impl Planner<'_> {
    /// Rewrites statically resolved PHP relative `require`/`require_once`/
    /// `include`/`include_once` paths (including `__DIR__ . '/...'` literal
    /// concatenations) both inbound and outbound, and lists PSR-4 `namespace`/
    /// `use` statements and dynamic includes under `needs_manual_review`.
    fn plan_php(&mut self) -> bool {
        let mut parser_missing = false;
        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let dir_changed = old_dir != new_dir;

        let mut moved_fqns: Vec<String> = Vec::new();
        if let Some(old_source) = self.read(&self.old) {
            if let Some(old_info) = parse_php_info(&old_source.text) {
                for (line, ns) in &old_info.namespaces {
                    if dir_changed {
                        self.flag(
                            &self.old.clone(),
                            *line,
                            ns,
                            format!(
                                "PSR-4 namespace `{ns}` is not rewritten automatically; verify namespace and composer.json mapping after moving to `{new_dir}`"
                            ),
                        );
                    }
                    for ty in &old_info.top_types {
                        moved_fqns.push(format!("{ns}\\{ty}"));
                    }
                }
            } else {
                parser_missing = true;
            }
        }

        for file in self.files_of(Family::Php) {
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_php_info(&source.text) else {
                parser_missing = true;
                continue;
            };
            let before_dir = parent_dir(&file).to_owned();
            let after_dir = parent_dir(self.located(&file)).to_owned();

            for inc in info.includes {
                match inc {
                    PhpInclude::RelativeString {
                        content,
                        value,
                        escaped,
                    } => {
                        let line = line_of(&source.text, content.start);
                        if value.starts_with('/') || value.contains("://") {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "non-relative PHP include path matches the moved file; not rewritten",
                                );
                            }
                            continue;
                        }
                        if escaped {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "PHP include path uses escapes; not rewritten",
                                );
                            }
                            continue;
                        }
                        let before_target = join_relative(&before_dir, &value)
                            .filter(|path| self.before.contains(path));
                        let after_target = join_relative(&after_dir, &value)
                            .filter(|path| self.after.contains(path));
                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this PHP include resolves to {} instead of {target}; not rewritten",
                                            after_target.as_deref().unwrap_or("no file")
                                        ),
                                    );
                                    continue;
                                }
                                let rewritten = relative_preserve_dot_slash(
                                    &after_dir,
                                    &desired,
                                    value.starts_with("./"),
                                );
                                let resolves = join_relative(&after_dir, &rewritten).as_deref()
                                    == Some(desired.as_str());
                                let printable = !rewritten.contains(['\'', '"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, content, rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "cannot express {desired} as a relative PHP include from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this PHP include resolves to {}; check it",
                                            self.new
                                        ),
                                    );
                                } else if include_dir_suffix_matches(&value, &self.old) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        "non-relative PHP include path may resolve via include_path; not rewritten",
                                    );
                                }
                            }
                        }
                    }
                    PhpInclude::DirConcat {
                        content,
                        value,
                        escaped,
                    } => {
                        let line = line_of(&source.text, content.start);
                        if escaped {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "PHP __DIR__ include path uses escapes; not rewritten",
                                );
                            }
                            continue;
                        }
                        let Some(rel_spec) = value.strip_prefix('/') else {
                            continue;
                        };
                        let before_target = join_relative(&before_dir, rel_spec)
                            .filter(|path| self.before.contains(path));
                        let after_target = join_relative(&after_dir, rel_spec)
                            .filter(|path| self.after.contains(path));
                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this __DIR__ include resolves to {} instead of {target}; not rewritten",
                                            after_target.as_deref().unwrap_or("no file")
                                        ),
                                    );
                                    continue;
                                }
                                let rel = relative_preserve_dot_slash(&after_dir, &desired, false);
                                let rewritten = format!("/{rel}");
                                let resolves = rewritten
                                    .strip_prefix('/')
                                    .and_then(|s| join_relative(&after_dir, s))
                                    .as_deref()
                                    == Some(desired.as_str());
                                let printable = !rewritten.contains(['\'', '"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, content, rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "cannot express {desired} as a __DIR__-relative PHP include from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this __DIR__ include resolves to {}; check it",
                                            self.new
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    PhpInclude::Dynamic { start, raw } => {
                        self.flag(
                            &file,
                            line_of(&source.text, start),
                            &raw,
                            "dynamic PHP include/require expression cannot be statically resolved; check if it references the moved file",
                        );
                    }
                }
            }

            if dir_changed && file != self.old && !moved_fqns.is_empty() {
                for use_ref in info.uses {
                    let matches = moved_fqns.iter().any(|fqn| {
                        use_ref.fqn.eq_ignore_ascii_case(fqn)
                            || use_ref
                                .fqn
                                .get(..fqn.len())
                                .is_some_and(|pfx| pfx.eq_ignore_ascii_case(fqn))
                                && use_ref.fqn.as_bytes().get(fqn.len()) == Some(&b'\\')
                    });
                    if matches {
                        self.flag(
                            &file,
                            use_ref.line,
                            &use_ref.fqn,
                            format!(
                                "PSR-4 `use {}` references a type declared in `{}`; update namespace/use manually",
                                use_ref.fqn, self.old
                            ),
                        );
                    }
                }
            }
        }

        if parser_missing {
            self.notes.push(
                "PHP grammar is not enabled in this build, so include/require paths were not rewritten"
                    .to_owned(),
            );
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// C#
// ---------------------------------------------------------------------------

fn csharp_identifier(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_') {
        return false;
    }
    !matches!(
        segment,
        "abstract"
            | "as"
            | "base"
            | "bool"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "checked"
            | "class"
            | "const"
            | "continue"
            | "decimal"
            | "default"
            | "delegate"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "event"
            | "explicit"
            | "extern"
            | "false"
            | "finally"
            | "fixed"
            | "float"
            | "for"
            | "foreach"
            | "goto"
            | "if"
            | "implicit"
            | "in"
            | "int"
            | "interface"
            | "internal"
            | "is"
            | "lock"
            | "long"
            | "namespace"
            | "new"
            | "null"
            | "object"
            | "operator"
            | "out"
            | "override"
            | "params"
            | "private"
            | "protected"
            | "public"
            | "readonly"
            | "ref"
            | "return"
            | "sbyte"
            | "sealed"
            | "short"
            | "sizeof"
            | "stackalloc"
            | "static"
            | "string"
            | "struct"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "uint"
            | "ulong"
            | "unchecked"
            | "unsafe"
            | "ushort"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "while"
    )
}

fn csharp_dotted_name(node: tree_sitter::Node<'_>, text: &str) -> Option<(String, bool)> {
    fn collect(
        node: tree_sitter::Node<'_>,
        text: &str,
        out: &mut Vec<String>,
        global_prefix: &mut bool,
    ) -> bool {
        match node.kind() {
            "identifier" => {
                let s = node_text(node, text);
                if s.is_empty() {
                    return false;
                }
                out.push(s.to_owned());
                true
            }
            "qualified_name" => {
                let Some(qualifier) = node.child_by_field_name("qualifier") else {
                    return false;
                };
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                collect(qualifier, text, out, global_prefix)
                    && collect(name, text, out, global_prefix)
            }
            "alias_qualified_name" => {
                let Some(alias) = node.child_by_field_name("alias") else {
                    return false;
                };
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                if node_text(alias, text) == "global" {
                    *global_prefix = true;
                    collect(name, text, out, global_prefix)
                } else {
                    false
                }
            }
            "member_access_expression" => {
                let Some(expr) = node.child_by_field_name("expression") else {
                    return false;
                };
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                collect(expr, text, out, global_prefix) && collect(name, text, out, global_prefix)
            }
            _ => false,
        }
    }
    let mut parts = Vec::new();
    let mut global_prefix = false;
    collect(node, text, &mut parts, &mut global_prefix).then(|| (parts.join("."), global_prefix))
}

struct CSharpUsing {
    is_global: bool,
    is_static: bool,
    alias: Option<String>,
    has_global_prefix: bool,
    rewritable: bool,
    target: String,
    range: Range<usize>,
    line: usize,
}

enum CSharpReflection {
    Literal { line: usize, value: String },
    Dynamic { line: usize, raw: String },
}

struct CSharpInfo {
    namespaces: Vec<(String, Range<usize>, usize)>,
    has_nested_namespace: bool,
    top_types: Vec<String>,
    usings: Vec<CSharpUsing>,
    reflections: Vec<CSharpReflection>,
    fqn_refs: Vec<(usize, String)>,
    tree: tree_sitter::Tree,
}

fn csharp_static_string(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    match node.kind() {
        "string_literal" => {
            let raw = node_text(node, text);
            if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
                return None;
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "escape_sequence" {
                    return None;
                }
            }
            Some(raw[1..raw.len() - 1].to_owned())
        }
        "verbatim_string_literal" => {
            let raw = node_text(node, text);
            let inner = raw.strip_prefix("@\"")?.strip_suffix('"')?;
            (!inner.contains("\"\"")).then(|| inner.to_owned())
        }
        "raw_string_literal" => {
            let mut cursor = node.walk();
            let content = node
                .named_children(&mut cursor)
                .find(|c| c.kind() == "raw_string_content")?;
            Some(node_text(content, text).trim().to_owned())
        }
        _ => None,
    }
}

fn csharp_is_type_decl_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "delegate_declaration"
    )
}

fn csharp_collect_top_types(
    parent: tree_sitter::Node<'_>,
    text: &str,
    out: &mut Vec<String>,
    has_nested_ns: &mut bool,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        if csharp_is_type_decl_kind(child.kind()) {
            if let Some(name) = child
                .child_by_field_name("name")
                .map(|n| node_text(n, text))
                .filter(|s| !s.is_empty())
            {
                out.push(name.to_owned());
            }
        } else if child.kind() == "namespace_declaration" {
            *has_nested_ns = true;
            if let Some(body) = child.child_by_field_name("body") {
                csharp_collect_top_types(body, text, out, has_nested_ns);
            }
        }
    }
}

fn parse_csharp_info(text: &str) -> Option<CSharpInfo> {
    let tree = parse_tree(Grammar::CSharp, text)?;
    let mut namespaces = Vec::new();
    let mut has_nested_namespace = false;
    let mut top_types = Vec::new();
    let mut usings = Vec::new();
    let mut reflections = Vec::new();
    let mut fqn_refs = Vec::new();

    {
        let root = tree.root_node();
        let mut rcur = root.walk();
        for child in root.named_children(&mut rcur) {
            match child.kind() {
                "file_scoped_namespace_declaration" => {
                    if let Some(name_node) = child.child_by_field_name("name")
                        && let Some((ns, has_global)) = csharp_dotted_name(name_node, text)
                        && !has_global
                    {
                        let range = name_node.byte_range();
                        namespaces.push((ns, range.clone(), line_of(text, range.start)));
                    }
                }
                "namespace_declaration" => {
                    if let Some(name_node) = child.child_by_field_name("name")
                        && let Some((ns, has_global)) = csharp_dotted_name(name_node, text)
                        && !has_global
                    {
                        let range = name_node.byte_range();
                        namespaces.push((ns, range.clone(), line_of(text, range.start)));
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        csharp_collect_top_types(
                            body,
                            text,
                            &mut top_types,
                            &mut has_nested_namespace,
                        );
                    }
                }
                kind if csharp_is_type_decl_kind(kind) => {
                    if let Some(name) = child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_types.push(name.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    walk_tree(&tree, |node| {
        match node.kind() {
            "comment" => return false,
            "using_directive" => {
                let mut is_global = false;
                let mut is_static = false;
                for i in 0..node.child_count() {
                    if let Some(ch) = node.child(i as u32) {
                        match ch.kind() {
                            "global" => is_global = true,
                            "static" => is_static = true,
                            _ => {}
                        }
                    }
                }
                let alias_node = node.child_by_field_name("name");
                let alias = alias_node
                    .map(|n| node_text(n, text))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let mut cur = node.walk();
                let target_node = node
                    .named_children(&mut cur)
                    .find(|ch| Some(*ch) != alias_node);
                if let Some(target_node) = target_node {
                    let range = target_node.byte_range();
                    let line = line_of(text, range.start);
                    if let Some((target, has_global_prefix)) = csharp_dotted_name(target_node, text)
                    {
                        usings.push(CSharpUsing {
                            is_global,
                            is_static,
                            alias,
                            has_global_prefix,
                            rewritable: !has_global_prefix,
                            target,
                            range,
                            line,
                        });
                    } else {
                        let raw = node_text(target_node, text).trim().to_owned();
                        if !raw.is_empty() {
                            usings.push(CSharpUsing {
                                is_global,
                                is_static,
                                alias,
                                has_global_prefix: raw.starts_with("global::"),
                                rewritable: false,
                                target: raw,
                                range,
                                line,
                            });
                        }
                    }
                }
                return false;
            }
            "file_scoped_namespace_declaration" => return false,
            "invocation_expression" => {
                if let Some(func) = node.child_by_field_name("function")
                    && func.kind() == "member_access_expression"
                    && func
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, text) == "GetType")
                    && func.child_by_field_name("expression").is_some_and(|expr| {
                        matches!(
                            node_text(expr, text),
                            "Type" | "System.Type" | "global::System.Type"
                        )
                    })
                    && let Some(arg0) = node
                        .child_by_field_name("arguments")
                        .and_then(|args| args.named_child(0))
                        .map(|arg| {
                            if arg.kind() == "argument" {
                                arg.named_child(0).unwrap_or(arg)
                            } else {
                                arg
                            }
                        })
                {
                    let line = line_of(text, arg0.start_byte());
                    if let Some(value) = csharp_static_string(arg0, text) {
                        reflections.push(CSharpReflection::Literal { line, value });
                    } else {
                        reflections.push(CSharpReflection::Dynamic {
                            line,
                            raw: node_text(node, text).to_owned(),
                        });
                    }
                }
            }
            "qualified_name" | "member_access_expression" => {
                let in_ns_header = node.parent().is_some_and(|p| {
                    p.kind() == "namespace_declaration"
                        && p.child_by_field_name("name") == Some(node)
                });
                let parent_is_chain = node.parent().is_some_and(|p| {
                    matches!(
                        p.kind(),
                        "qualified_name" | "member_access_expression" | "alias_qualified_name"
                    )
                });
                if !in_ns_header
                    && !parent_is_chain
                    && let Some((fqn, _)) = csharp_dotted_name(node, text)
                {
                    fqn_refs.push((line_of(text, node.start_byte()), fqn));
                }
            }
            _ => {}
        }
        true
    });

    Some(CSharpInfo {
        namespaces,
        has_nested_namespace,
        top_types,
        usings,
        reflections,
        fqn_refs,
        tree,
    })
}

fn csharp_unqualified_refs(
    info: &CSharpInfo,
    text: &str,
    targets: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let aliased_names: BTreeSet<&str> = info
        .usings
        .iter()
        .filter_map(|u| u.alias.as_deref())
        .collect();
    let mut found = BTreeMap::new();
    walk_tree(&info.tree, |node| {
        let kind = node.kind();
        if matches!(
            kind,
            "using_directive"
                | "file_scoped_namespace_declaration"
                | "comment"
                | "string_literal"
                | "verbatim_string_literal"
                | "raw_string_literal"
                | "character_literal"
                | "interpolated_string_text"
        ) {
            return false;
        }
        if kind == "identifier" {
            let name = node_text(node, text);
            if targets.contains(name) && !aliased_names.contains(name) && !found.contains_key(name)
            {
                let parent = node.parent();
                let skip = parent.is_some_and(|p| match p.kind() {
                    "member_access_expression" | "qualified_name" | "alias_qualified_name" => {
                        p.child_by_field_name("name") == Some(node)
                    }
                    "member_binding_expression" => p.child_by_field_name("name") == Some(node),
                    "namespace_declaration" => p.child_by_field_name("name") == Some(node),
                    pk if csharp_is_type_decl_kind(pk) => {
                        p.child_by_field_name("name") == Some(node)
                    }
                    _ => false,
                });
                if !skip {
                    found.insert(name.to_owned(), line_of(text, node.start_byte()));
                }
            }
        }
        true
    });
    found
}

fn csharp_find_csproj(files: &BTreeSet<String>, dir: &str) -> Option<(String, String)> {
    let mut cur = dir;
    loop {
        let prefix = if cur.is_empty() {
            String::new()
        } else {
            format!("{cur}/")
        };
        if let Some(found) = files.iter().find(|file| {
            file.ends_with(".csproj")
                && file.starts_with(&prefix)
                && !file[prefix.len()..].contains('/')
        }) {
            return Some((found.clone(), cur.to_owned()));
        }
        if cur.is_empty() {
            return None;
        }
        cur = parent_dir(cur);
    }
}

fn csharp_strip_xml_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            for b in after[..end + 3].bytes() {
                if b == b'\n' {
                    out.push('\n');
                }
            }
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn csharp_csproj_root_namespace(xml: &str, csproj_path: &str) -> Option<String> {
    let clean = csharp_strip_xml_comments(xml);
    let lower = clean.to_ascii_lowercase();
    if let Some(open) = lower.find("<rootnamespace>")
        && let Some(close) = lower[open + 15..].find("</rootnamespace>")
    {
        let raw = clean[open + 15..open + 15 + close].trim();
        if !raw.is_empty() && !raw.contains("$(") {
            return Some(raw.to_owned());
        }
    }
    let stem = file_name(csproj_path).strip_suffix(".csproj")?;
    (!stem.is_empty()).then(|| stem.to_owned())
}

fn csharp_rel_under<'a>(dir: &'a str, root: &str) -> Option<&'a str> {
    if root.is_empty() {
        Some(dir)
    } else if dir == root {
        Some("")
    } else {
        dir.strip_prefix(&format!("{root}/"))
    }
}

fn csharp_join_ns(root_ns: &str, rel_dir: &str) -> String {
    let rel_dotted = rel_dir.replace('/', ".");
    match (root_ns.is_empty(), rel_dotted.is_empty()) {
        (true, true) => String::new(),
        (true, false) => rel_dotted,
        (false, true) => root_ns.to_owned(),
        (false, false) => format!("{root_ns}.{rel_dotted}"),
    }
}

fn csharp_infer_root_ns<'a>(old_ns: &'a str, old_rel: &str) -> Option<&'a str> {
    if old_rel.is_empty() {
        return Some(old_ns);
    }
    let old_rel_dotted = old_rel.replace('/', ".");
    if old_ns == old_rel_dotted {
        Some("")
    } else {
        old_ns.strip_suffix(&format!(".{old_rel_dotted}"))
    }
}

enum CSharpNsMove {
    Unchanged,
    Changed { old_ns: String, new_ns: String },
    InvalidNewNs { old_ns: String, reason: String },
    ToGlobalNs { old_ns: String },
    FromGlobalNs { suggested: String },
    Unknown,
}

fn csharp_derive_new_namespace(
    old_dir: &str,
    new_dir: &str,
    old_ns: Option<&str>,
    old_proj_dir: Option<&str>,
    new_proj_dir: Option<&str>,
    new_root_ns: Option<&str>,
) -> CSharpNsMove {
    if old_dir == new_dir {
        return CSharpNsMove::Unchanged;
    }
    let Some(old_ns) = old_ns else {
        if let (Some(proj_dir), Some(root_ns)) = (new_proj_dir, new_root_ns)
            && let Some(new_rel) = csharp_rel_under(new_dir, proj_dir)
        {
            let suggested = csharp_join_ns(root_ns, new_rel);
            if !suggested.is_empty() && suggested.split('.').all(csharp_identifier) {
                return CSharpNsMove::FromGlobalNs { suggested };
            }
        }
        for root in ["src", "source", "tests", "test"] {
            if let Some(rel) = csharp_rel_under(new_dir, root)
                && !rel.is_empty()
            {
                let suggested = rel.replace('/', ".");
                if suggested.split('.').all(csharp_identifier) {
                    return CSharpNsMove::FromGlobalNs { suggested };
                }
            }
        }
        return CSharpNsMove::Unknown;
    };

    let candidate_new_ns: Option<String> = (|| {
        // 1. Project directory beside `*.csproj` (RootNamespace + relative subdirectories).
        if let Some(proj_dir) = old_proj_dir
            && let Some(old_rel) = csharp_rel_under(old_dir, proj_dir)
            && let Some(root_ns) = csharp_infer_root_ns(old_ns, old_rel)
        {
            if new_proj_dir == Some(proj_dir)
                && let Some(new_rel) = csharp_rel_under(new_dir, proj_dir)
            {
                return Some(csharp_join_ns(root_ns, new_rel));
            }
            if let (Some(npd), Some(nrns)) = (new_proj_dir, new_root_ns)
                && npd != proj_dir
                && let Some(new_rel) = csharp_rel_under(new_dir, npd)
            {
                return Some(csharp_join_ns(nrns, new_rel));
            }
        }

        // 2. Full declared namespace matches directory suffix (e.g. `src/Acme/Billing` -> `Acme.Billing`).
        let old_ns_path = old_ns.replace('.', "/");
        let full_match_root = if old_dir == old_ns_path {
            Some("")
        } else {
            old_dir.strip_suffix(&format!("/{old_ns_path}"))
        };
        if let Some(root) = full_match_root
            && let Some(new_rel) = csharp_rel_under(new_dir, root)
        {
            return Some(new_rel.replace('/', "."));
        }

        // 3. Standard source roots (`src/`, `tests/`, etc.) with inferred prefix root namespace.
        for root in ["src", "source", "tests", "test"] {
            if let Some(old_rel) = csharp_rel_under(old_dir, root)
                && let Some(root_ns) = csharp_infer_root_ns(old_ns, old_rel)
                && let Some(new_rel) = csharp_rel_under(new_dir, root)
            {
                return Some(csharp_join_ns(root_ns, new_rel));
            }
        }

        // 4. Bare workspace directory with inferred prefix root namespace (e.g. `Billing/Tax.cs` with `Acme.Billing`).
        if let Some(root_ns) = csharp_infer_root_ns(old_ns, old_dir) {
            return Some(csharp_join_ns(root_ns, new_dir));
        }

        None
    })();

    let Some(new_ns) = candidate_new_ns else {
        return CSharpNsMove::InvalidNewNs {
            old_ns: old_ns.to_owned(),
            reason: format!(
                "declared namespace `{old_ns}` does not match directory `{old_dir}` -> `{new_dir}`; namespace and usings were not rewritten"
            ),
        };
    };

    if new_ns.is_empty() {
        return CSharpNsMove::ToGlobalNs {
            old_ns: old_ns.to_owned(),
        };
    }
    if new_ns == old_ns {
        return CSharpNsMove::Unchanged;
    }
    if let Some(bad) = new_ns.split('.').find(|seg| !csharp_identifier(seg)) {
        return CSharpNsMove::InvalidNewNs {
            old_ns: old_ns.to_owned(),
            reason: format!(
                "destination namespace `{new_ns}` contains invalid C# identifier segment `{bad}`; namespace and usings were not rewritten"
            ),
        };
    }
    CSharpNsMove::Changed {
        old_ns: old_ns.to_owned(),
        new_ns,
    }
}

fn csharp_glob_seg_matches(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    for &pc in &p {
        let mut next = vec![false; t.len() + 1];
        if pc == '*' {
            let mut seen = false;
            for j in 0..=t.len() {
                seen |= dp[j];
                next[j] = seen;
            }
        } else {
            for j in 0..t.len() {
                if dp[j] && (pc == '?' || pc.eq_ignore_ascii_case(&t[j])) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[t.len()]
}

fn csharp_msbuild_glob_matches(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = segments(pattern);
    let path_segs: Vec<&str> = segments(path);
    let mut dp = vec![false; path_segs.len() + 1];
    dp[0] = true;
    for &ps in &pat_segs {
        let mut next = vec![false; path_segs.len() + 1];
        if ps == "**" {
            let mut seen = false;
            for j in 0..=path_segs.len() {
                seen |= dp[j];
                next[j] = seen;
            }
        } else {
            for j in 0..path_segs.len() {
                if dp[j] && csharp_glob_seg_matches(ps, path_segs[j]) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[path_segs.len()]
}

fn csharp_csproj_item_entries(xml: &str) -> Vec<(usize, String, String, String)> {
    let clean = csharp_strip_xml_comments(xml);
    let mut found = Vec::new();
    let bytes = clean.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let tag_start = i;
        let Some(rel_end) = clean[i..].find('>') else {
            break;
        };
        let tag_end = i + rel_end + 1;
        let tag = &clean[tag_start..tag_end];
        i = tag_end;
        let trimmed = tag.trim_start_matches('<').trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('?') || trimmed.starts_with('!') {
            continue;
        }
        let tag_name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .unwrap_or(trimmed.len());
        let tag_name = &trimmed[..tag_name_end];
        if !matches!(
            tag_name.to_ascii_lowercase().as_str(),
            "compile" | "none" | "content" | "embeddedresource"
        ) {
            continue;
        }
        let mut rest = &trimmed[tag_name_end..];
        let line = line_of(&clean, tag_start);
        while let Some(eq) = rest.find('=') {
            let attr = rest[..eq]
                .split_whitespace()
                .last()
                .unwrap_or_default()
                .trim();
            let after_eq = rest[eq + 1..].trim_start();
            let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') else {
                rest = after_eq;
                continue;
            };
            let after_q = &after_eq[1..];
            let Some(close_q) = after_q.find(quote) else {
                break;
            };
            let value = &after_q[..close_q];
            rest = &after_q[close_q + 1..];
            if matches!(
                attr.to_ascii_lowercase().as_str(),
                "include" | "update" | "remove"
            ) {
                for item in value.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    found.push((line, tag_name.to_owned(), attr.to_owned(), item.to_owned()));
                }
            }
        }
    }
    found
}

fn csharp_type_get_type_matches(value: &str, old_ns: &str, moved_types: &BTreeSet<String>) -> bool {
    let type_name = value.split(',').next().unwrap_or(value).trim();
    moved_types.iter().any(|ty| {
        let full = format!("{old_ns}.{ty}");
        type_name == full
            || type_name.starts_with(&format!("{full}+"))
            || type_name.starts_with(&format!("{full}`"))
    })
}

impl Planner<'_> {
    fn plan_csharp_csproj_reviews(&mut self) {
        let csproj_files: Vec<String> = self
            .editable
            .iter()
            .filter(|f| f.ends_with(".csproj"))
            .cloned()
            .collect();
        for csproj in csproj_files {
            let Some(source) = self.read(&csproj) else {
                continue;
            };
            let proj_dir = parent_dir(&csproj);
            for (line, tag, attr, raw_item) in csharp_csproj_item_entries(&source.text) {
                let norm = raw_item.replace('\\', "/");
                let has_glob = norm.contains(['*', '?']);
                let is_absolute =
                    norm.starts_with('/') || norm.contains("://") || norm.contains("$(");
                if is_absolute {
                    if include_dir_suffix_matches(&norm, &self.old) {
                        self.flag(
                            &csproj,
                            line,
                            &raw_item,
                            format!(
                                ".csproj <{tag} {attr}=\"{raw_item}\"> may reference `{}`; update manually",
                                self.old
                            ),
                        );
                    }
                    continue;
                }
                if has_glob {
                    let full_pat = if proj_dir.is_empty() {
                        norm.trim_start_matches("./").to_owned()
                    } else {
                        format!("{proj_dir}/{}", norm.trim_start_matches("./"))
                    };
                    let matches_old = csharp_msbuild_glob_matches(&full_pat, &self.old);
                    let matches_new = csharp_msbuild_glob_matches(&full_pat, &self.new);
                    if matches_old != matches_new {
                        self.flag(
                            &csproj,
                            line,
                            &raw_item,
                            format!(
                                ".csproj <{tag} {attr}=\"{raw_item}\"> glob coverage changes across `{}` -> `{}`; verify manually",
                                self.old, self.new
                            ),
                        );
                    }
                } else if let Some(resolved) = join_relative(proj_dir, &norm) {
                    if resolved == self.old || resolved.eq_ignore_ascii_case(&self.old) {
                        self.flag(
                            &csproj,
                            line,
                            &raw_item,
                            format!(
                                ".csproj <{tag} {attr}=\"{raw_item}\"> explicitly names moved file `{}`; update manually",
                                self.old
                            ),
                        );
                    } else if resolved == self.new || resolved.eq_ignore_ascii_case(&self.new) {
                        self.flag(
                            &csproj,
                            line,
                            &raw_item,
                            format!(
                                ".csproj <{tag} {attr}=\"{raw_item}\"> explicitly names destination `{}`; review manually",
                                self.new
                            ),
                        );
                    }
                }
            }
        }
    }

    /// Plans a C# `.cs` file move: updates block- or file-scoped `namespace`
    /// declarations and unambiguous `using` / `using static` / alias directives
    /// when a namespace or type moves cleanly, and reports `global using`,
    /// `.csproj` `<Compile Include=...>` entries, wildcard/same-namespace
    /// implicit references, and `Type.GetType(...)` calls under
    /// `needs_manual_review`.
    fn plan_csharp(&mut self) -> bool {
        if !Grammar::CSharp.is_available() {
            self.notes.push(
                "C# grammar is not enabled in this build, so namespace and using directives were not rewritten"
                    .to_owned(),
            );
            return false;
        }
        self.plan_csharp_csproj_reviews();

        let Some(old_source) = self.read(&self.old) else {
            return false;
        };
        let Some(old_info) = parse_csharp_info(&old_source.text) else {
            return false;
        };

        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let old_proj = csharp_find_csproj(&self.before, &old_dir);
        let new_proj = csharp_find_csproj(&self.after, &new_dir);
        let new_root_ns = new_proj.as_ref().and_then(|(csproj, _)| {
            self.read_text(csproj)
                .and_then(|s| csharp_csproj_root_namespace(&s.text, csproj))
        });

        if old_proj != new_proj && (old_proj.is_some() || new_proj.is_some()) {
            let from_proj = old_proj.as_ref().map_or("(none)", |(p, _)| p.as_str());
            let to_proj = new_proj.as_ref().map_or("(none)", |(p, _)| p.as_str());
            self.flag(
                &self.old.clone(),
                1,
                &format!("{from_proj} -> {to_proj}"),
                "moving across .csproj project boundaries; verify <ProjectReference> and assembly visibility manually",
            );
        }

        if old_info.has_nested_namespace || old_info.namespaces.len() > 1 {
            if old_dir != new_dir {
                let first = old_info
                    .namespaces
                    .first()
                    .map_or((String::from("namespace"), 1usize), |(ns, _, line)| {
                        (ns.clone(), *line)
                    });
                self.flag(
                    &self.old.clone(),
                    first.1,
                    &first.0,
                    "file declares multiple or nested namespaces; namespace and usings were not rewritten automatically",
                );
            }
            return true;
        }

        let old_ns_decl = old_info.namespaces.first().cloned();
        let ns_move = csharp_derive_new_namespace(
            &old_dir,
            &new_dir,
            old_ns_decl.as_ref().map(|(ns, _, _)| ns.as_str()),
            old_proj.as_ref().map(|(_, dir)| dir.as_str()),
            new_proj.as_ref().map(|(_, dir)| dir.as_str()),
            new_root_ns.as_deref(),
        );

        let (old_ns, new_ns) = match ns_move {
            CSharpNsMove::Unchanged => return true,
            CSharpNsMove::Changed { old_ns, new_ns } => (old_ns, new_ns),
            CSharpNsMove::InvalidNewNs { old_ns, reason } => {
                let line = old_ns_decl.as_ref().map_or(1, |(_, _, line)| *line);
                self.flag(&self.old.clone(), line, &old_ns, reason);
                return true;
            }
            CSharpNsMove::ToGlobalNs { old_ns } => {
                let line = old_ns_decl.as_ref().map_or(1, |(_, _, line)| *line);
                self.flag(
                    &self.old.clone(),
                    line,
                    &old_ns,
                    "moving into the global namespace removes the namespace declaration; update namespace and usings manually",
                );
                return true;
            }
            CSharpNsMove::FromGlobalNs { suggested } => {
                self.flag(
                    &self.old.clone(),
                    1,
                    &suggested,
                    format!(
                        "moved file has no namespace declaration; add `namespace {suggested};` and update callers manually"
                    ),
                );
                return true;
            }
            CSharpNsMove::Unknown => return true,
        };

        if let Some((_, ns_range, _)) = old_ns_decl {
            self.edit(&old_source, ns_range, new_ns.clone());
        }

        let mut moved_types: BTreeSet<String> = old_info.top_types.iter().cloned().collect();
        let old_stem = file_name(&self.old)
            .strip_suffix(".cs")
            .unwrap_or(file_name(&self.old));
        if moved_types.is_empty() && csharp_identifier(old_stem) {
            moved_types.insert(old_stem.to_owned());
        }

        let cs_files = self.files_of(Family::CSharp);
        let mut parsed_cs: Vec<(Source, CSharpInfo)> = Vec::new();
        let mut old_ns_has_siblings = false;
        let mut sibling_old_ns_types: BTreeSet<String> = BTreeSet::new();
        let mut ambiguous_types: BTreeSet<String> = BTreeSet::new();

        for file in cs_files {
            if file == self.old {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_csharp_info(&source.text) else {
                continue;
            };
            let declares_old_ns = info.namespaces.iter().any(|(ns, _, _)| ns == &old_ns);
            if declares_old_ns {
                old_ns_has_siblings = true;
                for ty in &info.top_types {
                    if moved_types.contains(ty) {
                        ambiguous_types.insert(ty.clone());
                    } else {
                        sibling_old_ns_types.insert(ty.clone());
                    }
                }
            }
            parsed_cs.push((source, info));
        }

        let unambiguous_types: BTreeSet<String> =
            moved_types.difference(&ambiguous_types).cloned().collect();
        let moved_list: String = moved_types.iter().cloned().collect::<Vec<_>>().join(", ");

        // Outbound same-namespace implicit references inside the moved file.
        if !sibling_old_ns_types.is_empty() {
            let refs = csharp_unqualified_refs(&old_info, &old_source.text, &sibling_old_ns_types);
            for (sibling, line) in refs {
                self.flag(
                    &self.old.clone(),
                    line,
                    &sibling,
                    format!(
                        "moved file implicitly referenced same-namespace type `{sibling}` from `{old_ns}`; add `using {old_ns};`"
                    ),
                );
            }
        }

        for (source, info) in &parsed_cs {
            let already_uses_new_ns = info.usings.iter().any(|u| {
                !u.is_global
                    && !u.is_static
                    && u.alias.is_none()
                    && !u.has_global_prefix
                    && u.target == new_ns
            });

            for u in &info.usings {
                let target_is_old_ns = u.target == old_ns;
                let static_or_alias_rewritten = (u.is_static || u.alias.is_some())
                    .then(|| jvm_rewrite_fqn(&u.target, &old_ns, &new_ns, &unambiguous_types, true))
                    .flatten();
                let static_or_alias_names_moved = (u.is_static || u.alias.is_some())
                    && (jvm_rewrite_fqn(&u.target, &old_ns, &new_ns, &moved_types, true).is_some()
                        || (!u.rewritable
                            && moved_types
                                .iter()
                                .any(|ty| u.target.contains(&format!("{old_ns}.{ty}")))));

                if u.is_global {
                    if target_is_old_ns || static_or_alias_names_moved {
                        self.flag(
                            &source.path,
                            u.line,
                            &format!("global using {}", u.target),
                            format!(
                                "global using directive affects the entire compilation across `{old_ns}` -> `{new_ns}`; update manually"
                            ),
                        );
                    }
                    continue;
                }

                if u.is_static || u.alias.is_some() {
                    if u.rewritable
                        && let Some(rewritten) = static_or_alias_rewritten
                    {
                        self.edit(source, u.range.clone(), rewritten);
                    } else if static_or_alias_names_moved {
                        let kind = if u.is_static {
                            "using static"
                        } else {
                            "using alias"
                        };
                        self.flag(
                            &source.path,
                            u.line,
                            &u.target,
                            format!(
                                "{kind} `{}` could not be rewritten unambiguously across `{old_ns}` -> `{new_ns}`; update manually",
                                u.target
                            ),
                        );
                    }
                    continue;
                }

                // Plain namespace-level `using Foo.Bar;`.
                if target_is_old_ns {
                    if !old_ns_has_siblings && u.rewritable && !already_uses_new_ns {
                        self.edit(source, u.range.clone(), new_ns.clone());
                    } else if already_uses_new_ns {
                        self.flag(
                            &source.path,
                            u.line,
                            &u.target,
                            format!(
                                "file already has `using {new_ns};`; remove or update `using {old_ns};` manually"
                            ),
                        );
                    } else {
                        self.flag(
                            &source.path,
                            u.line,
                            &u.target,
                            format!(
                                "wildcard namespace `using {old_ns};` still covers remaining types in `{old_ns}`; add `using {new_ns};` manually if moved type(s) ({moved_list}) are used"
                            ),
                        );
                    }
                }
            }

            for refl in &info.reflections {
                match refl {
                    CSharpReflection::Literal { line, value } => {
                        if csharp_type_get_type_matches(value, &old_ns, &moved_types) {
                            self.flag(
                                &source.path,
                                *line,
                                value,
                                format!(
                                    "Type.GetType reflection string names moved type in `{old_ns}`; update to `{new_ns}` manually"
                                ),
                            );
                        }
                    }
                    CSharpReflection::Dynamic { line, raw } => {
                        if raw.contains(&old_ns) || moved_types.iter().any(|ty| raw.contains(ty)) {
                            self.flag(
                                &source.path,
                                *line,
                                raw,
                                "dynamic Type.GetType expression may load a moved type; review manually",
                            );
                        }
                    }
                }
            }

            for (line, fqn) in &info.fqn_refs {
                if jvm_rewrite_fqn(fqn, &old_ns, &new_ns, &moved_types, true).is_some() {
                    self.flag(
                        &source.path,
                        *line,
                        fqn,
                        format!(
                            "fully-qualified reference `{fqn}` crosses namespace move `{old_ns}` -> `{new_ns}`; update manually"
                        ),
                    );
                }
            }

            if info.namespaces.iter().any(|(ns, _, _)| ns == &old_ns) && !moved_types.is_empty() {
                let refs = csharp_unqualified_refs(info, &source.text, &moved_types);
                for (ty, line) in refs {
                    self.flag(
                        &source.path,
                        line,
                        &ty,
                        format!(
                            "same-namespace reference to `{ty}` crosses namespace move `{old_ns}` -> `{new_ns}`; add `using {new_ns};`"
                        ),
                    );
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Elixir
// ---------------------------------------------------------------------------

fn elixir_clean_alias(raw: &str) -> String {
    if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        raw.chars().filter(|c| !c.is_whitespace()).collect()
    } else {
        raw.to_owned()
    }
}

fn elixir_static_string(node: tree_sitter::Node<'_>, text: &str) -> Option<(Range<usize>, String)> {
    if node.kind() != "string" {
        return None;
    }
    let range = node.byte_range();
    let raw = text.get(range.clone())?;
    if raw.starts_with("\"\"\"") || raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if matches!(child.kind(), "interpolation" | "escape_sequence") {
            return None;
        }
    }
    let content = range.start + 1..range.end - 1;
    Some((content.clone(), text[content].to_owned()))
}

fn elixir_snake_to_pascal(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for part in seg.split('_').filter(|p| !p.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
        }
    }
    out
}

fn elixir_strip_root(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix("lib/") {
        return Some(rest);
    }
    if let Some(rest) = path.strip_prefix("test/") {
        return Some(rest);
    }
    if let Some(after_apps) = path.strip_prefix("apps/")
        && let Some((_, rest)) = after_apps.split_once('/')
    {
        if let Some(lib_rest) = rest.strip_prefix("lib/") {
            return Some(lib_rest);
        }
        if let Some(test_rest) = rest.strip_prefix("test/") {
            return Some(test_rest);
        }
    }
    None
}

fn elixir_conventional_module(path: &str, declared: Option<&str>) -> Option<String> {
    let rel = elixir_strip_root(path)?;
    let no_ext = rel
        .strip_suffix(".exs")
        .or_else(|| rel.strip_suffix(".ex"))?;
    let declared_parts: Vec<&str> = declared.map_or_else(Vec::new, |d| d.split('.').collect());
    let mut parts = Vec::new();
    for (idx, seg) in segments(no_ext).into_iter().enumerate() {
        let pascal = elixir_snake_to_pascal(seg);
        if pascal.is_empty() {
            return None;
        }
        if let Some(&decl_seg) = declared_parts.get(idx)
            && decl_seg.eq_ignore_ascii_case(&pascal)
        {
            parts.push(decl_seg.to_owned());
        } else {
            parts.push(pascal);
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

enum ElixirRequireFile {
    RelativeToDir {
        content: Range<usize>,
        value: String,
    },
    RelativeToRoot {
        content: Range<usize>,
        value: String,
    },
    Dynamic {
        start: usize,
        raw: String,
    },
    EvalOrCompile {
        start: usize,
        kind: &'static str,
        value: Option<String>,
        raw: String,
    },
}

struct ElixirDirectiveRef {
    kind: &'static str,
    module: String,
    line: usize,
}

struct ElixirInfo {
    modules: Vec<(String, usize)>,
    directives: Vec<ElixirDirectiveRef>,
    qualified_refs: Vec<(String, usize)>,
    require_files: Vec<ElixirRequireFile>,
}

fn elixir_dot_call_parts<'a>(
    call: tree_sitter::Node<'a>,
    text: &'a str,
) -> Option<(&'a str, &'a str, tree_sitter::Node<'a>)> {
    if call.kind() != "call" {
        return None;
    }
    let target = call.child_by_field_name("target")?;
    if target.kind() != "dot" {
        return None;
    }
    let left = target.child_by_field_name("left")?;
    let right = target.child_by_field_name("right")?;
    if left.kind() != "alias" || right.kind() != "identifier" {
        return None;
    }
    let mut cur = call.walk();
    let args = call
        .named_children(&mut cur)
        .find(|c| c.kind() == "arguments")?;
    Some((node_text(left, text), node_text(right, text), args))
}

fn elixir_is_dir_ident(node: tree_sitter::Node<'_>, text: &str) -> bool {
    node.kind() == "identifier" && node_text(node, text) == "__DIR__"
}

fn elixir_path_relative_to_dir(
    node: tree_sitter::Node<'_>,
    text: &str,
) -> Option<(Range<usize>, String)> {
    let (module, func, args) = elixir_dot_call_parts(node, text)?;
    if module != "Path" {
        return None;
    }
    let arg0 = args.named_child(0)?;
    let arg1 = args.named_child(1)?;
    if args.named_child_count() != 2 {
        return None;
    }
    match func {
        "expand" if elixir_is_dir_ident(arg1, text) => elixir_static_string(arg0, text),
        "join" if elixir_is_dir_ident(arg0, text) => elixir_static_string(arg1, text),
        _ => None,
    }
}

fn elixir_resolve_alias_node(
    node: tree_sitter::Node<'_>,
    text: &str,
    enclosing: &[String],
) -> Option<String> {
    match node.kind() {
        "alias" => Some(elixir_clean_alias(node_text(node, text))),
        "identifier" if node_text(node, text) == "__MODULE__" => {
            (!enclosing.is_empty()).then(|| enclosing.join("."))
        }
        "dot" => {
            let left =
                elixir_resolve_alias_node(node.child_by_field_name("left")?, text, enclosing)?;
            let right = node.child_by_field_name("right")?;
            (right.kind() == "alias")
                .then(|| format!("{left}.{}", elixir_clean_alias(node_text(right, text))))
        }
        _ => None,
    }
}

fn parse_elixir_info(text: &str) -> Option<ElixirInfo> {
    let tree = parse_tree(Grammar::Elixir, text)?;
    let mut modules = Vec::new();
    let mut directives = Vec::new();
    let mut qualified_refs = Vec::new();
    let mut require_files = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn visit(
        node: tree_sitter::Node<'_>,
        text: &str,
        enclosing: &mut Vec<String>,
        modules: &mut Vec<(String, usize)>,
        directives: &mut Vec<ElixirDirectiveRef>,
        qualified_refs: &mut Vec<(String, usize)>,
        require_files: &mut Vec<ElixirRequireFile>,
    ) {
        if node.kind() == "comment" {
            return;
        }
        if node.kind() == "call"
            && let Some(target) = node.child_by_field_name("target")
        {
            if target.kind() == "identifier" {
                let name = node_text(target, text);
                let mut cur = node.walk();
                let args = node
                    .named_children(&mut cur)
                    .find(|c| c.kind() == "arguments");
                match name {
                    "defmodule" | "defprotocol" => {
                        if let Some(arg0) = args.and_then(|a| a.named_child(0))
                            && arg0.kind() == "alias"
                        {
                            let raw_name = elixir_clean_alias(node_text(arg0, text));
                            let full = if enclosing.is_empty() {
                                raw_name.clone()
                            } else {
                                format!("{}.{raw_name}", enclosing.join("."))
                            };
                            modules.push((full, line_of(text, arg0.start_byte())));
                            enclosing.push(raw_name);
                            let mut ccur = node.walk();
                            for ch in node.named_children(&mut ccur) {
                                if ch.kind() == "do_block" {
                                    visit(
                                        ch,
                                        text,
                                        enclosing,
                                        modules,
                                        directives,
                                        qualified_refs,
                                        require_files,
                                    );
                                }
                            }
                            enclosing.pop();
                            return;
                        }
                    }
                    "alias" | "import" | "use" | "require" => {
                        let kind = match name {
                            "alias" => "alias",
                            "import" => "import",
                            "use" => "use",
                            _ => "require",
                        };
                        if let Some(arg0) = args.and_then(|a| a.named_child(0)) {
                            if arg0.kind() == "dot"
                                && let Some(right) = arg0.child_by_field_name("right")
                                && right.kind() == "tuple"
                                && let Some(left) = arg0.child_by_field_name("left")
                                && let Some(prefix) =
                                    elixir_resolve_alias_node(left, text, enclosing)
                            {
                                let mut tcur = right.walk();
                                for item in right.named_children(&mut tcur) {
                                    if item.kind() == "alias" {
                                        let sub = elixir_clean_alias(node_text(item, text));
                                        directives.push(ElixirDirectiveRef {
                                            kind,
                                            module: format!("{prefix}.{sub}"),
                                            line: line_of(text, item.start_byte()),
                                        });
                                    }
                                }
                            } else if let Some(full) =
                                elixir_resolve_alias_node(arg0, text, enclosing)
                            {
                                directives.push(ElixirDirectiveRef {
                                    kind,
                                    module: full,
                                    line: line_of(text, arg0.start_byte()),
                                });
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            } else if let Some((module, func, args)) = elixir_dot_call_parts(node, text)
                && module == "Code"
                && matches!(func, "require_file" | "eval_file" | "compile_file")
            {
                let arg0 = args.named_child(0);
                let arg1 = args.named_child(1);
                if func == "require_file" {
                    if let Some(a0) = arg0 {
                        if args.named_child_count() == 2
                            && arg1.is_some_and(|a1| elixir_is_dir_ident(a1, text))
                        {
                            if let Some((content, value)) = elixir_static_string(a0, text) {
                                require_files
                                    .push(ElixirRequireFile::RelativeToDir { content, value });
                            } else {
                                require_files.push(ElixirRequireFile::Dynamic {
                                    start: node.start_byte(),
                                    raw: node_text(node, text).to_owned(),
                                });
                            }
                        } else if args.named_child_count() == 1 {
                            if let Some((content, value)) = elixir_path_relative_to_dir(a0, text) {
                                require_files
                                    .push(ElixirRequireFile::RelativeToDir { content, value });
                            } else if let Some((content, value)) = elixir_static_string(a0, text) {
                                require_files
                                    .push(ElixirRequireFile::RelativeToRoot { content, value });
                            } else {
                                require_files.push(ElixirRequireFile::Dynamic {
                                    start: node.start_byte(),
                                    raw: node_text(node, text).to_owned(),
                                });
                            }
                        } else {
                            require_files.push(ElixirRequireFile::Dynamic {
                                start: node.start_byte(),
                                raw: node_text(node, text).to_owned(),
                            });
                        }
                    }
                    return;
                }
                let kind = if func == "eval_file" {
                    "Code.eval_file"
                } else {
                    "Code.compile_file"
                };
                let val = arg0.and_then(|a0| {
                    elixir_static_string(a0, text)
                        .or_else(|| elixir_path_relative_to_dir(a0, text))
                        .map(|(_, v)| v)
                });
                require_files.push(ElixirRequireFile::EvalOrCompile {
                    start: node.start_byte(),
                    kind,
                    value: val,
                    raw: node_text(node, text).to_owned(),
                });
                return;
            }
        }
        if node.kind() == "dot"
            && let Some(left) = node.child_by_field_name("left")
            && left.kind() == "alias"
            && node
                .child_by_field_name("right")
                .is_some_and(|r| r.kind() == "identifier")
        {
            qualified_refs.push((
                elixir_clean_alias(node_text(left, text)),
                line_of(text, left.start_byte()),
            ));
        }

        let mut cur = node.walk();
        for child in node.named_children(&mut cur) {
            visit(
                child,
                text,
                enclosing,
                modules,
                directives,
                qualified_refs,
                require_files,
            );
        }
    }

    let mut enclosing = Vec::new();
    visit(
        tree.root_node(),
        text,
        &mut enclosing,
        &mut modules,
        &mut directives,
        &mut qualified_refs,
        &mut require_files,
    );

    Some(ElixirInfo {
        modules,
        directives,
        qualified_refs,
        require_files,
    })
}

fn elixir_find_mix_root(files: &BTreeSet<String>, dir: &str) -> String {
    let mut cur = dir;
    loop {
        let candidate = if cur.is_empty() {
            "mix.exs".to_owned()
        } else {
            format!("{cur}/mix.exs")
        };
        if files.contains(&candidate) {
            return cur.to_owned();
        }
        if cur.is_empty() {
            return String::new();
        }
        cur = parent_dir(cur);
    }
}

fn elixir_module_matches_moved(target: &str, moved_modules: &BTreeSet<String>) -> bool {
    moved_modules
        .iter()
        .any(|m| target == m || target.starts_with(&format!("{m}.")))
}

impl Planner<'_> {
    fn plan_elixir_mix_reviews(&mut self, moved_modules: &BTreeSet<String>) {
        let mix_files: Vec<String> = self
            .editable
            .iter()
            .filter(|f| file_name(f) == "mix.exs")
            .cloned()
            .collect();
        for mix_file in mix_files {
            if mix_file == self.old {
                continue;
            }
            let Some(source) = self.read(&mix_file) else {
                continue;
            };
            let Some(tree) = parse_tree(Grammar::Elixir, &source.text) else {
                continue;
            };
            let mix_dir = parent_dir(&mix_file);
            let mut flagged_strings = Vec::new();
            let mut flagged_aliases = Vec::new();
            walk_tree(&tree, |node| {
                if node.kind() == "comment" {
                    return false;
                }
                if node.kind() == "string"
                    && let Some((content, val)) = elixir_static_string(node, &source.text)
                {
                    let line = line_of(&source.text, content.start);
                    if !val.is_empty() && !val.starts_with('/') && !val.contains("://") {
                        let norm = val.trim_end_matches('/');
                        if let Some(resolved) = join_relative(mix_dir, norm) {
                            if resolved == self.old {
                                flagged_strings.push((
                                    line,
                                    val,
                                    format!(
                                        "mix.exs path explicitly references moved file `{}`; update manually",
                                        self.old
                                    ),
                                ));
                            } else if !resolved.is_empty() {
                                let prefix = format!("{resolved}/");
                                let covers_old = self.old.starts_with(&prefix);
                                let covers_new = self.new.starts_with(&prefix);
                                if covers_old && !covers_new {
                                    let reason = format!(
                                        "mix.exs path `{norm}` included `{}` before the move but does not cover `{}`; review manually",
                                        self.old, self.new
                                    );
                                    flagged_strings.push((line, val, reason));
                                } else if !covers_old && covers_new {
                                    let reason = format!(
                                        "mix.exs path `{norm}` now covers destination `{}`; review manually",
                                        self.new
                                    );
                                    flagged_strings.push((line, val, reason));
                                }
                            }
                        }
                    }
                    return false;
                }
                if node.kind() == "alias" && !moved_modules.is_empty() {
                    let alias_name = elixir_clean_alias(node_text(node, &source.text));
                    if elixir_module_matches_moved(&alias_name, moved_modules) {
                        flagged_aliases
                            .push((line_of(&source.text, node.start_byte()), alias_name));
                    }
                }
                true
            });
            for (line, spec, reason) in flagged_strings {
                self.flag(&mix_file, line, &spec, reason);
            }
            for (line, alias_name) in flagged_aliases {
                self.flag(
                    &mix_file,
                    line,
                    &alias_name,
                    format!(
                        "mix.exs references module `{alias_name}` declared in `{}`; update manually if module name changes",
                        self.old
                    ),
                );
            }
        }
    }

    /// Plans an Elixir `.ex`/`.exs` file move under `lib/`/`test/`: checks
    /// `defmodule` naming conventions, rewrites statically resolved relative
    /// `Code.require_file` paths (both inbound and outbound), and reports
    /// cross-file `alias`/`import`/`use`/`require`, qualified module calls,
    /// dynamic loads, and `mix.exs` path/module references under
    /// `needs_manual_review`.
    fn plan_elixir(&mut self) -> bool {
        if !Grammar::Elixir.is_available() {
            self.notes.push(
                "Elixir grammar is not enabled in this build, so require_file paths and module directives were not analyzed"
                    .to_owned(),
            );
            return false;
        }
        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let old_name = file_name(&self.old).to_owned();
        let old_stem = old_name
            .strip_suffix(".exs")
            .or_else(|| old_name.strip_suffix(".ex"))
            .unwrap_or(&old_name)
            .to_owned();
        let mix_root = elixir_find_mix_root(&self.before, &old_dir);

        let mut moved_modules: BTreeSet<String> = BTreeSet::new();
        if let Some(old_source) = self.read(&self.old)
            && let Some(old_info) = parse_elixir_info(&old_source.text)
        {
            for (mod_name, line) in &old_info.modules {
                moved_modules.insert(mod_name.clone());
                if let Some(expected) = elixir_conventional_module(&self.new, Some(mod_name))
                    && expected != *mod_name
                {
                    self.flag(
                        &self.old.clone(),
                        *line,
                        mod_name,
                        format!(
                            "conventional module name for `{}` is `{expected}`, while file declares `defmodule {mod_name}`; update module name and references manually if renaming",
                            self.new
                        ),
                    );
                }
            }
        }

        self.plan_elixir_mix_reviews(&moved_modules);

        for file in self.files_of(Family::Elixir) {
            if file_name(&file) == "mix.exs" {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_elixir_info(&source.text) else {
                continue;
            };
            let before_dir = parent_dir(&file).to_owned();
            let after_dir = parent_dir(self.located(&file)).to_owned();

            for req in info.require_files {
                match req {
                    ElixirRequireFile::RelativeToDir { content, value } => {
                        let line = line_of(&source.text, content.start);
                        if value.starts_with('/') {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "non-relative Code.require_file path matches the moved file; not rewritten",
                                );
                            }
                            continue;
                        }
                        let before_target =
                            join_relative(&before_dir, &value).filter(|p| self.before.contains(p));
                        let after_target =
                            join_relative(&after_dir, &value).filter(|p| self.after.contains(p));
                        match before_target {
                            Some(target) => {
                                let names_old = target == self.old;
                                let desired = if names_old {
                                    self.new.clone()
                                } else {
                                    target.clone()
                                };
                                if after_target.as_deref() == Some(desired.as_str()) {
                                    continue;
                                }
                                if !names_old && file != self.old {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this Code.require_file resolves to {} instead of {target}; not rewritten",
                                            after_target.as_deref().unwrap_or("no file")
                                        ),
                                    );
                                    continue;
                                }
                                let rewritten = relative_preserve_dot_slash(
                                    &after_dir,
                                    &desired,
                                    value.starts_with("./"),
                                );
                                let resolves = join_relative(&after_dir, &rewritten).as_deref()
                                    == Some(desired.as_str());
                                let printable = !rewritten.contains(['"', '\\', '\n', '\r']);
                                if resolves && printable {
                                    self.edit(&source, content, rewritten);
                                } else {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "cannot express {desired} as a relative Code.require_file path from {}; not rewritten",
                                            self.located(&file)
                                        ),
                                    );
                                }
                            }
                            None => {
                                if after_target.as_deref() == Some(self.new.as_str()) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        format!(
                                            "after the move this Code.require_file resolves to {}; check it",
                                            self.new
                                        ),
                                    );
                                } else if include_dir_suffix_matches(&value, &self.old) {
                                    self.flag(
                                        &file,
                                        line,
                                        &value,
                                        "Code.require_file path did not resolve before the move; not rewritten",
                                    );
                                }
                            }
                        }
                    }
                    ElixirRequireFile::RelativeToRoot { content, value } => {
                        let line = line_of(&source.text, content.start);
                        if value.starts_with('/') {
                            if include_dir_suffix_matches(&value, &self.old) {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    "absolute Code.require_file path matches the moved file; not rewritten",
                                );
                            }
                            continue;
                        }
                        let before_target =
                            join_relative(&mix_root, &value).filter(|p| self.before.contains(p));
                        if before_target.as_deref() == Some(self.old.as_str()) {
                            let keep_dot_slash = value.starts_with("./");
                            let rewritten =
                                relative_preserve_dot_slash(&mix_root, &self.new, keep_dot_slash);
                            let resolves = join_relative(&mix_root, &rewritten).as_deref()
                                == Some(self.new.as_str());
                            let printable = !rewritten.contains(['"', '\\', '\n', '\r']);
                            if resolves && printable {
                                self.edit(&source, content, rewritten);
                            } else {
                                self.flag(
                                    &file,
                                    line,
                                    &value,
                                    format!(
                                        "cannot express {} relative to project root for Code.require_file; not rewritten",
                                        self.new
                                    ),
                                );
                            }
                        } else if include_dir_suffix_matches(&value, &self.old) {
                            self.flag(
                                &file,
                                line,
                                &value,
                                "Code.require_file path did not resolve from project root; check manually",
                            );
                        }
                    }
                    ElixirRequireFile::Dynamic { start, raw } => {
                        let mentions = raw.contains(&old_stem)
                            || raw.contains(&old_name)
                            || (file == self.old && old_dir != new_dir);
                        if mentions {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                &raw,
                                "dynamic or interpolated Code.require_file cannot be statically resolved; check manually",
                            );
                        }
                    }
                    ElixirRequireFile::EvalOrCompile {
                        start,
                        kind,
                        value,
                        raw,
                    } => {
                        let matches = value.as_deref().is_some_and(|v| {
                            join_relative(&before_dir, v).as_deref() == Some(self.old.as_str())
                                || join_relative(&mix_root, v).as_deref() == Some(self.old.as_str())
                                || include_dir_suffix_matches(v, &self.old)
                        }) || (value.is_none()
                            && (raw.contains(&old_stem)
                                || raw.contains(&old_name)
                                || (file == self.old && old_dir != new_dir)));
                        if matches {
                            self.flag(
                                &file,
                                line_of(&source.text, start),
                                value.as_deref().unwrap_or(&raw),
                                format!("{kind} references the moved file; update manually"),
                            );
                        }
                    }
                }
            }

            if file != self.old && !moved_modules.is_empty() {
                let mut flagged_lines: BTreeSet<(usize, String)> = BTreeSet::new();
                for dir_ref in info.directives {
                    if elixir_module_matches_moved(&dir_ref.module, &moved_modules) {
                        flagged_lines.insert((dir_ref.line, dir_ref.module.clone()));
                        self.flag(
                            &file,
                            dir_ref.line,
                            &dir_ref.module,
                            format!(
                                "`{} {}` references module from moved file `{}`; review if module name changes",
                                dir_ref.kind, dir_ref.module, self.old
                            ),
                        );
                    }
                }
                for (qmod, line) in info.qualified_refs {
                    if elixir_module_matches_moved(&qmod, &moved_modules)
                        && !flagged_lines.contains(&(line, qmod.clone()))
                    {
                        self.flag(
                            &file,
                            line,
                            &qmod,
                            format!(
                                "module call `{qmod}` references module from moved file `{}`; review if module name changes",
                                self.old
                            ),
                        );
                    }
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Swift
// ---------------------------------------------------------------------------

struct SwiftPackageEntry {
    line: usize,
    value: Option<String>,
    raw: String,
}

struct SwiftPackageTarget {
    name: String,
    root: String,
    custom_path: Option<(usize, String)>,
    sources: Vec<SwiftPackageEntry>,
    has_explicit_sources: bool,
    exclude: Vec<SwiftPackageEntry>,
    resources: Vec<SwiftPackageEntry>,
}

struct SwiftPackageInfo {
    targets: Vec<SwiftPackageTarget>,
}

struct SwiftImport {
    module: String,
    full: String,
    testable: bool,
    line: usize,
}

struct SwiftInfo {
    top_decls: Vec<String>,
    imports: Vec<SwiftImport>,
    tree: tree_sitter::Tree,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SwiftTargetLoc {
    pkg_dir: String,
    name: String,
    root: String,
}

fn swift_static_string(node: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    if node.kind() != "line_string_literal" {
        return None;
    }
    let raw = node_text(node, text);
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if matches!(child.kind(), "interpolated_expression" | "str_escaped_char") {
            return None;
        }
    }
    Some(raw[1..raw.len() - 1].to_owned())
}

fn swift_extract_string_array(
    value_node: tree_sitter::Node<'_>,
    text: &str,
) -> Vec<SwiftPackageEntry> {
    let mut out = Vec::new();
    if value_node.kind() == "array_literal" {
        let mut cursor = value_node.walk();
        for elem in value_node.named_children(&mut cursor) {
            let line = line_of(text, elem.start_byte());
            let raw = node_text(elem, text).to_owned();
            let value = swift_static_string(elem, text);
            out.push(SwiftPackageEntry { line, value, raw });
        }
    } else {
        out.push(SwiftPackageEntry {
            line: line_of(text, value_node.start_byte()),
            value: None,
            raw: node_text(value_node, text).to_owned(),
        });
    }
    out
}

fn swift_extract_resource_array(
    value_node: tree_sitter::Node<'_>,
    text: &str,
) -> Vec<SwiftPackageEntry> {
    let mut out = Vec::new();
    if value_node.kind() != "array_literal" {
        return out;
    }
    let mut cursor = value_node.walk();
    for elem in value_node.named_children(&mut cursor) {
        if elem.kind() != "call_expression" {
            continue;
        }
        let mut ccur = elem.walk();
        let Some(suffix) = elem
            .named_children(&mut ccur)
            .find(|c| c.kind() == "call_suffix")
        else {
            continue;
        };
        let mut scur = suffix.walk();
        let Some(vargs) = suffix
            .named_children(&mut scur)
            .find(|c| c.kind() == "value_arguments")
        else {
            continue;
        };
        if let Some(first_arg) = vargs.named_child(0)
            && let Some(val) = first_arg.child_by_field_name("value")
        {
            out.push(SwiftPackageEntry {
                line: line_of(text, val.start_byte()),
                value: swift_static_string(val, text),
                raw: node_text(val, text).to_owned(),
            });
        }
    }
    out
}

fn swift_target_call_method<'a>(call: tree_sitter::Node<'a>, text: &'a str) -> Option<&'a str> {
    let callee = call.named_child(0)?;
    match callee.kind() {
        "navigation_expression" => callee
            .child_by_field_name("suffix")
            .and_then(|s| s.child_by_field_name("suffix"))
            .map(|m| node_text(m, text)),
        "prefix_expression" => callee
            .child_by_field_name("operation")
            .filter(|op| op.kind() == ".")
            .and_then(|_| callee.child_by_field_name("target"))
            .map(|t| node_text(t, text)),
        "simple_identifier" => {
            let parent = call.parent()?;
            let is_dot_prefix = parent.kind() == "prefix_expression"
                && parent
                    .child_by_field_name("operation")
                    .is_some_and(|op| op.kind() == ".");
            is_dot_prefix.then(|| node_text(callee, text))
        }
        _ => None,
    }
}

fn parse_swift_package(text: &str, pkg_dir: &str) -> Option<SwiftPackageInfo> {
    let tree = parse_tree(Grammar::Swift, text)?;
    let mut targets = Vec::new();
    walk_tree(&tree, |node| {
        if node.kind().contains("comment") {
            return false;
        }
        if node.kind() == "call_expression"
            && let Some(method) = swift_target_call_method(node, text)
        {
            let mut cur = node.walk();
            if let Some(suffix) = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "call_suffix")
            {
                let default_dir = match method {
                    "target" | "executableTarget" | "macro" | "systemLibrary" => Some("Sources"),
                    "testTarget" => Some("Tests"),
                    "plugin" => Some("Plugins"),
                    _ => None,
                };
                if let Some(default_dir) = default_dir {
                    let mut scur = suffix.walk();
                    if let Some(vargs) = suffix
                        .named_children(&mut scur)
                        .find(|c| c.kind() == "value_arguments")
                    {
                        let mut name: Option<String> = None;
                        let mut custom_path: Option<(usize, String)> = None;
                        let mut sources = Vec::new();
                        let mut has_explicit_sources = false;
                        let mut exclude = Vec::new();
                        let mut resources = Vec::new();
                        let mut acur = vargs.walk();
                        for arg in vargs.named_children(&mut acur) {
                            if arg.kind() != "value_argument" {
                                continue;
                            }
                            let label = arg
                                .child_by_field_name("name")
                                .map(|n| node_text(n, text).trim());
                            let Some(val) = arg.child_by_field_name("value") else {
                                continue;
                            };
                            match label {
                                Some("name") => {
                                    name = swift_static_string(val, text);
                                }
                                Some("path") => {
                                    if let Some(p) = swift_static_string(val, text) {
                                        custom_path = Some((line_of(text, val.start_byte()), p));
                                    }
                                }
                                Some("sources") => {
                                    has_explicit_sources = true;
                                    sources = swift_extract_string_array(val, text);
                                }
                                Some("exclude") => {
                                    exclude = swift_extract_string_array(val, text);
                                }
                                Some("resources") => {
                                    resources = swift_extract_resource_array(val, text);
                                }
                                _ => {}
                            }
                        }
                        if let Some(name) = name {
                            let root = if let Some((_, ref rel_path)) = custom_path {
                                join_relative(pkg_dir, rel_path).unwrap_or_else(|| {
                                    join_dir(pkg_dir, rel_path.trim_start_matches("./"))
                                })
                            } else {
                                join_dir(pkg_dir, &format!("{default_dir}/{name}"))
                            };
                            targets.push(SwiftPackageTarget {
                                name,
                                root,
                                custom_path,
                                sources,
                                has_explicit_sources,
                                exclude,
                                resources,
                            });
                        }
                    }
                }
            }
        }
        true
    });
    Some(SwiftPackageInfo { targets })
}

fn parse_swift_info(text: &str) -> Option<SwiftInfo> {
    let tree = parse_tree(Grammar::Swift, text)?;
    let mut top_decls = Vec::new();
    let mut imports = Vec::new();
    {
        let root = tree.root_node();
        let mut cur = root.walk();
        for child in root.named_children(&mut cur) {
            match child.kind() {
                "class_declaration" => {
                    let decl_kind = child
                        .child_by_field_name("declaration_kind")
                        .map(|k| node_text(k, text));
                    if decl_kind != Some("extension")
                        && let Some(name) = child
                            .child_by_field_name("name")
                            .map(|n| node_text(n, text))
                            .filter(|s| !s.is_empty())
                    {
                        top_decls.push(name.to_owned());
                    }
                }
                "protocol_declaration" | "typealias_declaration" | "function_declaration" => {
                    if let Some(name) = child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, text))
                        .filter(|s| !s.is_empty())
                    {
                        top_decls.push(name.to_owned());
                    }
                }
                "property_declaration" => {
                    if let Some(pat) = child.child_by_field_name("name")
                        && let Some(id) = pat.child_by_field_name("bound_identifier")
                    {
                        let name = node_text(id, text);
                        if !name.is_empty() {
                            top_decls.push(name.to_owned());
                        }
                    }
                }
                "import_declaration" => {
                    let mut testable = false;
                    let mut id_parts = Vec::new();
                    let mut icur = child.walk();
                    for part in child.named_children(&mut icur) {
                        if part.kind() == "modifiers" && node_text(part, text).contains("@testable")
                        {
                            testable = true;
                        } else if part.kind() == "identifier" {
                            let mut pcur = part.walk();
                            for seg in part.named_children(&mut pcur) {
                                if seg.kind() == "simple_identifier" {
                                    id_parts.push(node_text(seg, text).to_owned());
                                }
                            }
                        }
                    }
                    if let Some(module) = id_parts.first().cloned() {
                        imports.push(SwiftImport {
                            module,
                            full: id_parts.join("."),
                            testable,
                            line: line_of(text, child.start_byte()),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Some(SwiftInfo {
        top_decls,
        imports,
        tree,
    })
}

fn swift_unqualified_refs(
    info: &SwiftInfo,
    text: &str,
    targets: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    walk_tree(&info.tree, |node| {
        let kind = node.kind();
        if kind.contains("comment")
            || matches!(
                kind,
                "import_declaration"
                    | "line_string_literal"
                    | "multi_line_string_literal"
                    | "raw_string_literal"
            )
        {
            return false;
        }
        if matches!(kind, "simple_identifier" | "type_identifier") {
            let name = node_text(node, text);
            if targets.contains(name) && !found.contains_key(name) {
                let skip = node.parent().is_some_and(|p| match p.kind() {
                    "navigation_suffix" => p.child_by_field_name("suffix") == Some(node),
                    "value_argument_label" => true,
                    "class_declaration"
                    | "protocol_declaration"
                    | "typealias_declaration"
                    | "function_declaration" => p.child_by_field_name("name") == Some(node),
                    _ => false,
                });
                if !skip {
                    found.insert(name.to_owned(), line_of(text, node.start_byte()));
                }
            }
        }
        true
    });
    found
}

fn swift_find_package_root(files: &BTreeSet<String>, dir: &str) -> Option<(String, String)> {
    let mut cur = dir;
    loop {
        let candidate = if cur.is_empty() {
            "Package.swift".to_owned()
        } else {
            format!("{cur}/Package.swift")
        };
        if files.contains(&candidate) {
            return Some((candidate, cur.to_owned()));
        }
        if cur.is_empty() {
            return None;
        }
        cur = parent_dir(cur);
    }
}

fn swift_path_inside_root(path: &str, root: &str) -> bool {
    if root.is_empty() {
        true
    } else {
        path == root || path.starts_with(&format!("{root}/"))
    }
}

fn swift_target_location(
    path: &str,
    pkg_dir: Option<&str>,
    pkg_info: Option<&SwiftPackageInfo>,
) -> Option<SwiftTargetLoc> {
    if let (Some(pdir), Some(info)) = (pkg_dir, pkg_info) {
        let best = info
            .targets
            .iter()
            .filter(|t| swift_path_inside_root(path, &t.root))
            .max_by_key(|t| t.root.len());
        if let Some(target) = best {
            return Some(SwiftTargetLoc {
                pkg_dir: pdir.to_owned(),
                name: target.name.clone(),
                root: target.root.clone(),
            });
        }
    }
    let base = pkg_dir.unwrap_or("");
    let rel = csharp_rel_under(path, base)?;
    for container in ["Sources", "Tests", "Plugins"] {
        if let Some(after) = rel.strip_prefix(&format!("{container}/"))
            && let Some((target_name, _rest)) = after.split_once('/')
            && !target_name.is_empty()
        {
            return Some(SwiftTargetLoc {
                pkg_dir: base.to_owned(),
                name: target_name.to_owned(),
                root: join_dir(base, &format!("{container}/{target_name}")),
            });
        }
    }
    None
}

impl Planner<'_> {
    fn plan_swift_package_reviews(&mut self, pkg_file: &str, pkg_info: &SwiftPackageInfo) {
        for target in &pkg_info.targets {
            let old_in_target = swift_path_inside_root(&self.old, &target.root);
            let new_in_target = swift_path_inside_root(&self.new, &target.root);

            if let Some((line, ref custom_path)) = target.custom_path
                && old_in_target
                && !new_in_target
            {
                self.flag(
                    pkg_file,
                    line,
                    custom_path,
                    format!(
                        "Package.swift target `{}` custom `path:` covered `{}` but does not cover `{}`; review manually",
                        target.name, self.old, self.new
                    ),
                );
            }

            let mut new_covered_by_sources = false;
            for entry in &target.sources {
                match &entry.value {
                    Some(val) => {
                        let norm = val.trim_end_matches('/');
                        let Some(resolved) = join_relative(&target.root, norm) else {
                            continue;
                        };
                        let covers_old =
                            resolved == self.old || self.old.starts_with(&format!("{resolved}/"));
                        let covers_new =
                            resolved == self.new || self.new.starts_with(&format!("{resolved}/"));
                        if covers_new {
                            new_covered_by_sources = true;
                        }
                        if resolved == self.old {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` explicit `sources:` entry names moved file `{}`; update manually",
                                    target.name, self.old
                                ),
                            );
                        } else if resolved == self.new {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` explicit `sources:` entry names destination `{}`; review manually",
                                    target.name, self.new
                                ),
                            );
                        } else if covers_old && !covers_new {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` `sources:` entry `{val}` covered `{}` but does not cover `{}`; update manually",
                                    target.name, self.old, self.new
                                ),
                            );
                        }
                    }
                    None => {
                        if old_in_target || new_in_target {
                            self.flag(
                                pkg_file,
                                entry.line,
                                &entry.raw,
                                format!(
                                    "Package.swift target `{}` has non-literal `sources:` entry; review manually",
                                    target.name
                                ),
                            );
                        }
                    }
                }
            }
            if target.has_explicit_sources && new_in_target && !new_covered_by_sources {
                let line = target.sources.first().map_or(1, |e| e.line);
                self.flag(
                    pkg_file,
                    line,
                    &target.name,
                    format!(
                        "Package.swift target `{}` uses an explicit `sources:` list that does not include `{}`; add the destination path manually",
                        target.name, self.new
                    ),
                );
            }

            for entry in &target.exclude {
                match &entry.value {
                    Some(val) => {
                        let norm = val.trim_end_matches('/');
                        let Some(resolved) = join_relative(&target.root, norm) else {
                            continue;
                        };
                        let covers_old =
                            resolved == self.old || self.old.starts_with(&format!("{resolved}/"));
                        let covers_new =
                            resolved == self.new || self.new.starts_with(&format!("{resolved}/"));
                        if resolved == self.old {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` `exclude:` entry names moved file `{}`; update manually",
                                    target.name, self.old
                                ),
                            );
                        } else if resolved == self.new {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` `exclude:` entry excludes destination `{}`; review manually",
                                    target.name, self.new
                                ),
                            );
                        } else if covers_old != covers_new {
                            self.flag(
                                pkg_file,
                                entry.line,
                                val,
                                format!(
                                    "Package.swift target `{}` `exclude:` directory `{val}` changes coverage across `{}` -> `{}`; review manually",
                                    target.name, self.old, self.new
                                ),
                            );
                        }
                    }
                    None => {
                        if old_in_target || new_in_target {
                            self.flag(
                                pkg_file,
                                entry.line,
                                &entry.raw,
                                format!(
                                    "Package.swift target `{}` has non-literal `exclude:` entry; review manually",
                                    target.name
                                ),
                            );
                        }
                    }
                }
            }

            for entry in &target.resources {
                if let Some(ref val) = entry.value
                    && let Some(resolved) = join_relative(&target.root, val.trim_end_matches('/'))
                    && (resolved == self.old || resolved == self.new)
                {
                    self.flag(
                        pkg_file,
                        entry.line,
                        val,
                        format!(
                            "Package.swift target `{}` `resources:` entry names moved path; review manually",
                            target.name
                        ),
                    );
                }
            }
        }
    }

    /// Plans a Swift `.swift` file move within SwiftPM packages
    /// (`Sources/<Target>/...` / `Tests/<Target>/...`), flagging `Package.swift`
    /// explicit `sources:`/`exclude:` entries and cross-target moves (including
    /// cross-target `import` and same-target implicit references) under
    /// `needs_manual_review`.
    fn plan_swift(&mut self) -> bool {
        if !Grammar::Swift.is_available() {
            self.notes.push(
                "Swift grammar is not enabled in this build, so SwiftPM targets and imports were not analyzed"
                    .to_owned(),
            );
            return false;
        }
        if file_name(&self.old) == "Package.swift" {
            self.flag(
                &self.old.clone(),
                1,
                "Package.swift",
                "moving Package.swift changes the SwiftPM package root; verify target paths manually",
            );
            return true;
        }

        let old_dir = parent_dir(&self.old).to_owned();
        let new_dir = parent_dir(&self.new).to_owned();
        let old_pkg = swift_find_package_root(&self.before, &old_dir);
        let new_pkg = swift_find_package_root(&self.after, &new_dir);

        let mut pkg_infos: BTreeMap<String, SwiftPackageInfo> = BTreeMap::new();
        for pkg in old_pkg.iter().chain(new_pkg.iter()) {
            let (pkg_file, pkg_dir) = pkg;
            if pkg_infos.contains_key(pkg_file) {
                continue;
            }
            if let Some(source) = self.read(pkg_file)
                && let Some(info) = parse_swift_package(&source.text, pkg_dir)
            {
                self.plan_swift_package_reviews(pkg_file, &info);
                pkg_infos.insert(pkg_file.clone(), info);
            }
        }

        let old_pkg_info = old_pkg.as_ref().and_then(|(f, _)| pkg_infos.get(f));
        let new_pkg_info = new_pkg.as_ref().and_then(|(f, _)| pkg_infos.get(f));
        let old_target = swift_target_location(
            &self.old,
            old_pkg.as_ref().map(|(_, d)| d.as_str()),
            old_pkg_info,
        );
        let new_target = swift_target_location(
            &self.new,
            new_pkg.as_ref().map(|(_, d)| d.as_str()),
            new_pkg_info,
        );

        let cross_target = old_target != new_target;
        if !cross_target {
            return true;
        }

        let old_label = old_target
            .as_ref()
            .map_or("(no target)", |t| t.name.as_str());
        let new_label = new_target
            .as_ref()
            .map_or("(no target)", |t| t.name.as_str());
        self.flag(
            &self.old.clone(),
            1,
            &format!("{old_label} -> {new_label}"),
            format!(
                "moving across SwiftPM targets (`{old_label}` -> `{new_label}`) changes module boundaries; update `import` declarations, Package.swift dependencies, and `public`/`internal` visibility manually"
            ),
        );

        let Some(old_source) = self.read(&self.old) else {
            return true;
        };
        let Some(old_info) = parse_swift_info(&old_source.text) else {
            return true;
        };
        let moved_decls: BTreeSet<String> = old_info.top_decls.iter().cloned().collect();

        if let Some(ref nt) = new_target {
            for imp in &old_info.imports {
                if imp.module == nt.name {
                    self.flag(
                        &self.old.clone(),
                        imp.line,
                        &imp.full,
                        format!(
                            "moved file now lives in target `{}`; `import {}` is now a self-import and should be removed",
                            nt.name, imp.full
                        ),
                    );
                }
            }
        }

        let Some(ref ot) = old_target else {
            return true;
        };
        let moved_list: String = moved_decls.iter().cloned().collect::<Vec<_>>().join(", ");

        for file in self.files_of(Family::Swift) {
            if file == self.old || file_name(&file) == "Package.swift" {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let Some(info) = parse_swift_info(&source.text) else {
                continue;
            };
            for imp in &info.imports {
                if imp.module == ot.name {
                    let testable = if imp.testable { "@testable " } else { "" };
                    let detail = if moved_list.is_empty() {
                        String::new()
                    } else {
                        format!(" ({moved_list})")
                    };
                    self.flag(
                        &file,
                        imp.line,
                        &format!("{testable}import {}", imp.full),
                        format!(
                            "Swift import of `{}` may rely on declaration(s){detail} moved from target `{old_label}` to `{new_label}`; update imports and Package.swift dependencies manually",
                            ot.name
                        ),
                    );
                }
            }
            if swift_path_inside_root(&file, &ot.root) && !moved_decls.is_empty() {
                let refs = swift_unqualified_refs(&info, &source.text, &moved_decls);
                for (sym, line) in refs {
                    self.flag(
                        &file,
                        line,
                        &sym,
                        format!(
                            "same-target reference to `{sym}` crosses SwiftPM target move `{old_label}` -> `{new_label}`; add `import {new_label}` and target dependency manually"
                        ),
                    );
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Rust
// ---------------------------------------------------------------------------

/// A crate root: the file a Cargo target starts compiling from.
struct RustRoot {
    file: String,
    lib: bool,
}

/// An out-of-line `mod name;` item and the file it loads.
struct RustDecl {
    root: usize,
    parent: String,
    child: String,
    name: String,
    /// The module name's bytes in `parent`.
    ident: Range<usize>,
    /// A `#[path = "…"]` attribute: its literal's content bytes and value.
    path_attr: Option<(Range<usize>, String)>,
    /// The inline `mod { }` blocks around the item.
    inline: Vec<String>,
    /// The loaded module's path in its crate.
    module: Vec<String>,
    /// Declared `pub mod`.
    public: bool,
    /// Every enclosing inline `mod { }` block around the declaration is `pub`.
    inline_public: bool,
}

/// The module trees of one Cargo package's crates.
#[derive(Default)]
struct RustTree {
    package_dir: Option<String>,
    package_name: Option<String>,
    roots: Vec<RustRoot>,
    lib_name: Option<String>,
    /// For each file, the crates that compile it and its module path there.
    units: BTreeMap<String, Vec<(usize, Vec<String>)>>,
    decls: Vec<RustDecl>,
    /// Lines of Cargo.toml target `path` entries that name OLD.
    manifest_mentions: Vec<(String, usize, String)>,
    /// The names the package's dependencies take in its code.
    deps: BTreeSet<String>,
}

/// One `mod` item without a body, as found in a file.
struct RustModItem {
    name: String,
    ident: Range<usize>,
    inline: Vec<String>,
    path_attr: Option<(Range<usize>, String)>,
    public: bool,
    inline_public: bool,
}

/// Crates every Rust crate can name without a dependency.
const PRELUDE_CRATES: &[&str] = &["std", "core", "alloc", "proc_macro", "test"];

const RUST_KEYWORDS: &str = "as async await break const continue crate dyn else enum extern false \
    fn for gen if impl in let loop match mod move mut pub ref return self Self static struct super \
    trait true type unsafe use where while abstract become box do final macro override priv try \
    typeof unsized virtual yield";

fn rust_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && name != "_"
        && chars.all(|c| c == '_' || c.is_alphanumeric())
        && !RUST_KEYWORDS
            .split_ascii_whitespace()
            .any(|keyword| keyword == name)
}

fn clean_ident(ident: &syn::Ident) -> String {
    let text = ident.to_string();
    text.strip_prefix("r#").map_or(text.clone(), str::to_owned)
}

/// Where syn's offsets start in `text`: after a byte order mark and a `#!` line.
fn rust_offset(text: &str, file: &syn::File) -> usize {
    usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8()
        + file.shebang.as_ref().map_or(0, String::len)
}

/// The `#[path = "…"]` value of an item and its literal's content bytes.
fn path_attribute(
    attrs: &[syn::Attribute],
    text: &str,
    offset: usize,
) -> Option<(Range<usize>, String)> {
    attrs.iter().find_map(|attribute| {
        if !attribute.path().is_ident("path") {
            return None;
        }
        let syn::Meta::NameValue(meta) = &attribute.meta else {
            return None;
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(literal),
            ..
        }) = &meta.value
        else {
            return None;
        };
        let span = literal.span().byte_range();
        let raw = text.get(span.start + offset..span.end + offset)?;
        let open = raw.find('"')? + 1;
        let close = raw.rfind('"')?;
        (open <= close).then(|| {
            (
                span.start + offset + open..span.start + offset + close,
                literal.value(),
            )
        })
    })
}

fn collect_rust_mods(
    items: &[syn::Item],
    inline: &mut Vec<String>,
    inline_public: bool,
    text: &str,
    offset: usize,
    out: &mut Vec<RustModItem>,
) {
    for item in items {
        let syn::Item::Mod(module) = item else {
            continue;
        };
        let is_pub = matches!(module.vis, syn::Visibility::Public(_));
        match &module.content {
            Some((_, inner)) => {
                inline.push(clean_ident(&module.ident));
                collect_rust_mods(inner, inline, inline_public && is_pub, text, offset, out);
                inline.pop();
            }
            None => {
                let span = module.ident.span().byte_range();
                out.push(RustModItem {
                    name: clean_ident(&module.ident),
                    ident: span.start + offset..span.end + offset,
                    inline: inline.clone(),
                    path_attr: path_attribute(&module.attrs, text, offset),
                    public: is_pub,
                    inline_public,
                });
            }
        }
    }
}

/// What in a Rust file depends on its own directory: modules it loads, and
/// `include!`-family macros.
#[derive(Default)]
struct RustDependents {
    /// `mod x;` items without `#[path]`, at any depth.
    children: Vec<String>,
    /// `mod x;` items with `#[path]`, and whether each is inside an inline module.
    path_attrs: Vec<bool>,
    includes: usize,
}

struct IncludeCounter(usize);

impl<'ast> syn::visit::Visit<'ast> for IncludeCounter {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac.path.segments.last().is_some_and(|segment| {
            matches!(
                segment.ident.to_string().as_str(),
                "include" | "include_str" | "include_bytes"
            )
        }) {
            self.0 += 1;
        }
    }
}

fn rust_dependents(text: &str) -> RustDependents {
    let mut found = RustDependents::default();
    let Ok(file) = justless_syntax::rust_syntax::parse_file(text) else {
        return found;
    };
    let offset = rust_offset(text, &file);
    let mut mods = Vec::new();
    collect_rust_mods(&file.items, &mut Vec::new(), true, text, offset, &mut mods);
    for module in mods {
        if module.path_attr.is_some() {
            found.path_attrs.push(!module.inline.is_empty());
        } else {
            found.children.push(module.name);
        }
    }
    let mut counter = IncludeCounter(0);
    syn::visit::Visit::visit_file(&mut counter, &file);
    found.includes = counter.0;
    found
}

/// The item list of the inline module at `inline` inside `items`.
fn items_at<'a>(items: &'a [syn::Item], inline: &[String]) -> Option<&'a [syn::Item]> {
    let Some((first, rest)) = inline.split_first() else {
        return Some(items);
    };
    items.iter().find_map(|item| match item {
        syn::Item::Mod(module) if clean_ident(&module.ident) == *first => {
            items_at(&module.content.as_ref()?.1, rest)
        }
        _ => None,
    })
}

/// Names an item list declares in the type namespace, with whether each is a
/// module, plus the names its `use` items bind.
fn type_names(items: &[&syn::Item]) -> BTreeMap<String, bool> {
    let mut names = BTreeMap::new();
    for item in items {
        let (ident, module) = match item {
            syn::Item::Mod(item) => (&item.ident, true),
            syn::Item::Struct(item) => (&item.ident, false),
            syn::Item::Enum(item) => (&item.ident, false),
            syn::Item::Union(item) => (&item.ident, false),
            syn::Item::Trait(item) => (&item.ident, false),
            syn::Item::TraitAlias(item) => (&item.ident, false),
            syn::Item::Type(item) => (&item.ident, false),
            syn::Item::ExternCrate(item) => (
                item.rename
                    .as_ref()
                    .map_or(&item.ident, |(_, rename)| rename),
                false,
            ),
            _ => continue,
        };
        names.insert(clean_ident(ident), module);
    }
    names
}

fn use_bound_names(tree: &syn::UseTree, last: Option<&syn::Ident>, out: &mut BTreeSet<String>) {
    match tree {
        syn::UseTree::Path(path) => use_bound_names(&path.tree, Some(&path.ident), out),
        syn::UseTree::Name(name) if name.ident == "self" => {
            if let Some(last) = last {
                out.insert(clean_ident(last));
            }
        }
        syn::UseTree::Name(name) => {
            out.insert(clean_ident(&name.ident));
        }
        syn::UseTree::Rename(rename) => {
            out.insert(clean_ident(&rename.rename));
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                use_bound_names(tree, last, out);
            }
        }
    }
}

/// What the module being renamed is and what it becomes.
struct RustTarget<'a> {
    /// Its path in its crate.
    module: &'a [String],
    name: &'a str,
    new_name: &'a str,
    /// The crate name(s) the visited file reaches this library through.
    libs: &'a [String],
    /// Whether `module` is directly publicly reachable from external crates
    /// (every `mod` along the path is `pub`).
    public_path: bool,
    /// Whether the library crate publicly re-exports the moved module (or the
    /// module is `pub` inside a non-public ancestor and may be re-exported).
    reexported_externally: bool,
    /// The paths of the out-of-line modules its crate declares.
    known: &'a BTreeSet<Vec<String>>,
    /// A dependency shares the module's name, so `name::` may be that crate.
    shared_name: bool,
}

/// A name a scope binds to a module path that leads to the target.
#[derive(Clone)]
struct Bound {
    path: Vec<String>,
    /// The name is the module's own and is renamed with it.
    follows: bool,
}

/// One module body or block: the type-namespace items it declares, the names
/// its `use` items bind and the modules it glob-imports.
#[derive(Default)]
struct RustScope {
    /// A module body's path in its crate; `None` for a block.
    module: Option<Vec<String>>,
    items: BTreeMap<String, bool>,
    /// Every name its `use` items bind, wherever they lead.
    imported: BTreeSet<String>,
    bindings: BTreeMap<String, Bound>,
    globs: Vec<Vec<String>>,
}

/// What a scope makes of a name: nothing, something other than a path to the
/// target, or a module path and whether the name follows the rename.
enum Named {
    Nothing,
    Other,
    Path(Vec<String>, bool),
}

/// Finds every path segment, `use` item and macro mention that names the
/// target module in one file, resolving `crate::`, `self::`, `super::`, the
/// library's name, bindings from `use` and glob imports through each scope.
/// A path that may reach the module through an import it cannot follow is
/// listed for review.
struct RustVisitor<'a> {
    text: &'a str,
    offset: usize,
    target: &'a RustTarget<'a>,
    same_crate: bool,
    module: Vec<String>,
    scopes: Vec<RustScope>,
    edits: Vec<(Range<usize>, String)>,
    reviews: Vec<(usize, String, String)>,
}

impl RustVisitor<'_> {
    fn span(&self, ident: &syn::Ident) -> Range<usize> {
        let raw = ident.span().byte_range();
        raw.start + self.offset..raw.end + self.offset
    }

    fn leads(&self, path: &[String]) -> bool {
        self.target.module.starts_with(path)
    }

    /// The open module body of this file whose path is `path`.
    fn open_module(&self, path: &[String]) -> Option<&RustScope> {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.module.as_deref() == Some(path))
    }

    /// Whether a path can still lead to the target: a prefix of the target's
    /// path, or a module of this file whose imports may reach it.
    fn reaches(&self, path: &[String]) -> bool {
        self.leads(path) || self.open_module(path).is_some()
    }

    fn rename(&mut self, ident: &syn::Ident) {
        let range = self.span(ident);
        let name = self.target.name;
        if self
            .text
            .get(range.clone())
            .is_some_and(|text| text == name || text.strip_prefix("r#") == Some(name))
        {
            self.edits.push((range, self.target.new_name.to_owned()));
        }
    }

    fn review(&mut self, ident: &syn::Ident, specifier: String, reason: &str) {
        let at = self.span(ident).start;
        self.reviews.push((at, specifier, reason.to_owned()));
    }

    /// Lists a path through the module's name that could not be resolved.
    fn unresolved(&mut self, ident: &syn::Ident, specifier: String) {
        self.review(
            ident,
            specifier,
            "may name the moved module through an import justless could not follow; not rewritten",
        );
    }

    /// What `name` names in `scope`: a binding, a module item, or a name a
    /// glob brings in, following globs of module bodies open in this file.
    fn in_scope(&self, scope: &RustScope, name: &str, depth: usize) -> Named {
        if let Some(bound) = scope.bindings.get(name) {
            return Named::Path(bound.path.clone(), bound.follows);
        }
        if let Some(&module) = scope.items.get(name) {
            return match &scope.module {
                Some(path) if module && self.same_crate => {
                    let mut path = path.clone();
                    path.push(name.to_owned());
                    Named::Path(path, true)
                }
                _ => Named::Other,
            };
        }
        if scope.imported.contains(name) {
            return Named::Other;
        }
        for glob in &scope.globs {
            if depth < 4
                && let Some(source) = self.open_module(glob)
            {
                match self.in_scope(source, name, depth + 1) {
                    Named::Nothing => {}
                    found => return found,
                }
            }
            let mut path = glob.clone();
            path.push(name.to_owned());
            if self.leads(&path) {
                return Named::Path(path, true);
            }
        }
        Named::Nothing
    }

    /// What a leading name resolves to, and whether that name is the module's
    /// own and follows its rename.
    fn lookup(&self, name: &str) -> Named {
        for scope in self.scopes.iter().rev() {
            match self.in_scope(scope, name, 0) {
                Named::Nothing => {}
                found => return found,
            }
            if scope.module.is_some() {
                break;
            }
        }
        if !self.same_crate && self.target.libs.iter().any(|lib| lib == name) {
            return Named::Path(Vec::new(), false);
        }
        Named::Nothing
    }

    /// Where a path's first segment leads, and whether nothing in scope
    /// explains it.
    fn first(&self, name: &str, leading_colon: bool) -> (Option<(Vec<String>, bool)>, bool) {
        if leading_colon {
            let lib = !self.same_crate && self.target.libs.iter().any(|lib| lib == name);
            return (lib.then(|| (Vec::new(), false)), false);
        }
        let found = match name {
            "crate" => self.same_crate.then(|| (Vec::new(), false)),
            "self" => self.same_crate.then(|| (self.module.clone(), false)),
            "super" => {
                let mut path = self.module.clone();
                let parent = path.pop().is_some() && self.same_crate;
                parent.then_some((path, false))
            }
            "Self" => None,
            _ => match self.lookup(name) {
                Named::Path(path, follows) => Some((path, follows)),
                Named::Other => None,
                Named::Nothing => return (None, true),
            },
        };
        (found, false)
    }

    /// One step of a path: `None` at the start, then each segment.
    fn step(
        &self,
        base: Option<&Vec<String>>,
        ident: &syn::Ident,
        leading_colon: bool,
    ) -> Option<(Vec<String>, bool)> {
        let name = clean_ident(ident);
        let Some(base) = base else {
            return self.first(&name, leading_colon).0;
        };
        let mut path = base.clone();
        match name.as_str() {
            "super" => {
                path.pop()?;
            }
            "self" => {}
            _ => {
                // A module of this file reaches a name through its imports.
                if let Some(scope) = self.open_module(base)
                    && let Named::Path(found, follows) = self.in_scope(scope, &name, 0)
                {
                    return Some((found, follows));
                }
                path.push(name);
            }
        }
        Some((path, true))
    }

    /// Whether a step to `next` through `ident` is one to list: the module's
    /// name, reached through a path that names no known module.
    fn lost(&self, ident: &syn::Ident, next: &[String]) -> bool {
        clean_ident(ident) == self.target.name
            && (self.same_crate || self.target.reexported_externally)
            && !self.target.known.contains(next)
            && next != self.target.module
    }

    /// Whether a leading `name` that nothing in scope explains should be
    /// listed: the module's name, in a file that can reach it.
    fn lost_first(&self, ident: &syn::Ident) -> bool {
        clean_ident(ident) == self.target.name
            && !self.target.shared_name
            && (self.same_crate
                || self
                    .target
                    .libs
                    .iter()
                    .any(|lib| self.text.contains(lib.as_str())))
    }

    /// Flags a target-named segment inside a `use` subtree rooted under the
    /// library crate when the library re-exports the moved module elsewhere.
    fn flag_external_reexport_use(&mut self, tree: &syn::UseTree, prefix: &[String]) {
        match tree {
            syn::UseTree::Path(path) => {
                let mut next = prefix.to_vec();
                next.push(clean_ident(&path.ident));
                if clean_ident(&path.ident) == self.target.name
                    && !self.target.known.contains(&next)
                    && next.as_slice() != self.target.module
                {
                    self.review(
                        &path.ident,
                        format!("use …::{}", self.target.name),
                        "may reach the moved module through a library re-export; not rewritten",
                    );
                    return;
                }
                self.flag_external_reexport_use(&path.tree, &next);
            }
            syn::UseTree::Name(name) if name.ident != "self" => {
                let mut next = prefix.to_vec();
                next.push(clean_ident(&name.ident));
                if clean_ident(&name.ident) == self.target.name
                    && !self.target.known.contains(&next)
                    && next.as_slice() != self.target.module
                {
                    self.review(
                        &name.ident,
                        format!("use …::{}", self.target.name),
                        "may reach the moved module through a library re-export; not rewritten",
                    );
                }
            }
            syn::UseTree::Rename(rename) if rename.ident != "self" => {
                let mut next = prefix.to_vec();
                next.push(clean_ident(&rename.ident));
                if clean_ident(&rename.ident) == self.target.name
                    && !self.target.known.contains(&next)
                    && next.as_slice() != self.target.module
                {
                    self.review(
                        &rename.ident,
                        format!("use …::{}", self.target.name),
                        "may reach the moved module through a library re-export; not rewritten",
                    );
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.flag_external_reexport_use(item, prefix);
                }
            }
            syn::UseTree::Name(_) | syn::UseTree::Rename(_) | syn::UseTree::Glob(_) => {}
        }
    }

    fn can_rewrite_direct(&self) -> bool {
        self.same_crate || self.target.public_path
    }

    /// Checks the first `usable` segments of `path`: a segment that turns its
    /// prefix into the target module is renamed.
    fn check_segments(&mut self, path: &syn::Path, usable: usize) {
        let leading = path.leading_colon.is_some();
        let segments: Vec<&syn::PathSegment> = path.segments.iter().collect();
        let mut base: Option<Vec<String>> = None;
        for (at, segment) in segments.iter().enumerate().take(usable) {
            let shown = || {
                let parts: Vec<String> = segments[..=at]
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                format!("{}::…", parts.join("::"))
            };
            let next = match &base {
                None => {
                    let (found, unexplained) = self.first(&clean_ident(&segment.ident), leading);
                    if found.is_none() && unexplained && self.lost_first(&segment.ident) {
                        self.unresolved(&segment.ident, shown());
                    }
                    found
                }
                Some(_) => self.step(base.as_ref(), &segment.ident, leading),
            };
            let Some((next, follows)) = next else {
                return;
            };
            if next.as_slice() == self.target.module {
                if follows && clean_ident(&segment.ident) == self.target.name {
                    if self.can_rewrite_direct() {
                        self.rename(&segment.ident);
                    } else if self.target.reexported_externally {
                        self.review(
                            &segment.ident,
                            shown(),
                            "may reach the moved module through a library re-export; not rewritten",
                        );
                    }
                }
                return;
            }
            if base.is_some() && self.lost(&segment.ident, &next) {
                if !self.same_crate {
                    self.review(
                        &segment.ident,
                        shown(),
                        "may reach the moved module through a library re-export; not rewritten",
                    );
                } else {
                    self.unresolved(&segment.ident, shown());
                }
                return;
            }
            if !self.reaches(&next) {
                if !self.same_crate && self.target.reexported_externally && base.is_some() {
                    let mut prefix = next;
                    for (rest_at, rest_seg) in segments.iter().enumerate().take(usable).skip(at + 1)
                    {
                        prefix.push(clean_ident(&rest_seg.ident));
                        if clean_ident(&rest_seg.ident) == self.target.name
                            && !self.target.known.contains(&prefix)
                            && prefix.as_slice() != self.target.module
                        {
                            let parts: Vec<String> = segments[..=rest_at]
                                .iter()
                                .map(|s| s.ident.to_string())
                                .collect();
                            self.review(
                                &rest_seg.ident,
                                format!("{}::…", parts.join("::")),
                                "may reach the moved module through a library re-export; not rewritten",
                            );
                            break;
                        }
                    }
                }
                return;
            }
            base = Some(next);
        }
    }

    fn check_path(&mut self, path: &syn::Path) {
        self.check_segments(path, path.segments.len().saturating_sub(1));
    }

    /// The first step of a `use` tree, listing a leading module name that
    /// nothing explains.
    fn use_step(
        &mut self,
        base: Option<&Vec<String>>,
        ident: &syn::Ident,
        leading_colon: bool,
    ) -> Option<(Vec<String>, bool)> {
        if base.is_some() {
            let next = self.step(base, ident, leading_colon)?;
            if next.0.as_slice() != self.target.module && self.lost(ident, &next.0) {
                if !self.same_crate {
                    self.review(
                        ident,
                        format!("use …::{}", self.target.name),
                        "may reach the moved module through a library re-export; not rewritten",
                    );
                } else {
                    self.unresolved(ident, format!("use …::{}", self.target.name));
                }
                return None;
            }
            return Some(next);
        }
        let (found, unexplained) = self.first(&clean_ident(ident), leading_colon);
        if found.is_none() && unexplained && self.lost_first(ident) {
            self.unresolved(ident, format!("use {}::…", self.target.name));
        }
        found
    }

    /// Rewrites a `use` tree's segments that name the target.
    fn check_use(
        &mut self,
        tree: &syn::UseTree,
        base: Option<Vec<String>>,
        leading_colon: bool,
        public: bool,
    ) {
        let reexport = "re-exports the module under its own name, which is now the new name; check users of the re-export";
        match tree {
            syn::UseTree::Path(path) => {
                let Some((next, follows)) =
                    self.use_step(base.as_ref(), &path.ident, leading_colon)
                else {
                    return;
                };
                if next.as_slice() == self.target.module {
                    if follows && clean_ident(&path.ident) == self.target.name {
                        if self.can_rewrite_direct() {
                            self.rename(&path.ident);
                            if public && use_tree_reexports_self(&path.tree) {
                                self.review(
                                    &path.ident,
                                    format!("pub use …::{}", self.target.name),
                                    reexport,
                                );
                            }
                        } else if self.target.reexported_externally {
                            self.review(
                                &path.ident,
                                format!("use …::{}", self.target.name),
                                "may reach the moved module through a library re-export; not rewritten",
                            );
                        }
                    }
                    return;
                }
                if self.reaches(&next) {
                    self.check_use(&path.tree, Some(next), false, public);
                } else if !self.same_crate && self.target.reexported_externally && base.is_some() {
                    self.flag_external_reexport_use(&path.tree, &next);
                }
            }
            syn::UseTree::Name(name) => {
                if name.ident == "self" {
                    return;
                }
                let next = if base.is_none() {
                    self.first(&clean_ident(&name.ident), leading_colon).0
                } else {
                    self.use_step(base.as_ref(), &name.ident, leading_colon)
                };
                if let Some((next, follows)) = next
                    && next.as_slice() == self.target.module
                    && follows
                    && clean_ident(&name.ident) == self.target.name
                {
                    if self.can_rewrite_direct() {
                        self.rename(&name.ident);
                        if public {
                            self.review(
                                &name.ident,
                                format!("pub use …::{}", self.target.name),
                                reexport,
                            );
                        }
                    } else if self.target.reexported_externally {
                        self.review(
                            &name.ident,
                            format!("use …::{}", self.target.name),
                            "may reach the moved module through a library re-export; not rewritten",
                        );
                    }
                }
            }
            syn::UseTree::Rename(rename) => {
                if rename.ident == "self" {
                    return;
                }
                let next = if base.is_none() {
                    self.first(&clean_ident(&rename.ident), leading_colon).0
                } else {
                    self.use_step(base.as_ref(), &rename.ident, leading_colon)
                };
                if let Some((next, follows)) = next
                    && next.as_slice() == self.target.module
                    && follows
                    && clean_ident(&rename.ident) == self.target.name
                {
                    if self.can_rewrite_direct() {
                        self.rename(&rename.ident);
                    } else if self.target.reexported_externally {
                        self.review(
                            &rename.ident,
                            format!("use …::{}", self.target.name),
                            "may reach the moved module through a library re-export; not rewritten",
                        );
                    }
                }
            }
            syn::UseTree::Glob(_) => {}
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.check_use(tree, base.clone(), leading_colon, public);
                }
            }
        }
    }

    /// Collects the bindings a `use` tree adds to `scope`.
    fn bind_use(
        &self,
        tree: &syn::UseTree,
        base: Option<Vec<String>>,
        leading_colon: bool,
        scope: &mut RustScope,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                if let Some((next, _)) = self.step(base.as_ref(), &path.ident, leading_colon)
                    && self.reaches(&next)
                {
                    let last = Some(clean_ident(&path.ident));
                    self.bind_use_inner(&path.tree, next, last, scope);
                }
            }
            other => {
                if let Some(base) = base {
                    self.bind_use_inner(other, base, None, scope);
                } else if let syn::UseTree::Name(name) = other
                    && let Some((path, follows)) =
                        self.first(&clean_ident(&name.ident), leading_colon).0
                    && self.leads(&path)
                {
                    let own = path.as_slice() == self.target.module && follows;
                    scope
                        .bindings
                        .insert(clean_ident(&name.ident), Bound { path, follows: own });
                } else if let syn::UseTree::Rename(rename) = other
                    && let Some((path, _)) =
                        self.first(&clean_ident(&rename.ident), leading_colon).0
                    && self.leads(&path)
                {
                    scope.bindings.insert(
                        clean_ident(&rename.rename),
                        Bound {
                            path,
                            follows: false,
                        },
                    );
                } else if let syn::UseTree::Group(group) = other {
                    for tree in &group.items {
                        self.bind_use(tree, None, leading_colon, scope);
                    }
                }
            }
        }
    }

    fn bind_use_inner(
        &self,
        tree: &syn::UseTree,
        base: Vec<String>,
        last: Option<String>,
        scope: &mut RustScope,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                if let Some((next, _)) = self.step(Some(&base), &path.ident, false)
                    && self.reaches(&next)
                {
                    self.bind_use_inner(&path.tree, next, Some(clean_ident(&path.ident)), scope);
                }
            }
            syn::UseTree::Name(name) => {
                let (bound, path, own) = if name.ident == "self" {
                    let Some(last) = last else {
                        return;
                    };
                    (last, base, true)
                } else {
                    let Some((path, follows)) = self.step(Some(&base), &name.ident, false) else {
                        return;
                    };
                    (clean_ident(&name.ident), path, follows)
                };
                if self.leads(&path) {
                    let follows =
                        own && path.as_slice() == self.target.module && bound == self.target.name;
                    scope.bindings.insert(bound, Bound { path, follows });
                }
            }
            syn::UseTree::Rename(rename) => {
                let path = if rename.ident == "self" {
                    Some(base)
                } else {
                    self.step(Some(&base), &rename.ident, false)
                        .map(|(path, _)| path)
                };
                if let Some(path) = path
                    && self.leads(&path)
                    && rename.rename != "_"
                {
                    scope.bindings.insert(
                        clean_ident(&rename.rename),
                        Bound {
                            path,
                            follows: false,
                        },
                    );
                }
            }
            syn::UseTree::Glob(_) => {
                if self.reaches(&base) && base.as_slice() != self.target.module {
                    scope.globs.push(base);
                }
            }
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.bind_use_inner(tree, base.clone(), last.clone(), scope);
                }
            }
        }
    }

    /// Opens a scope for `items`, resolving its `use` and `extern crate`
    /// bindings, which may build on each other, until they settle.
    fn open(&mut self, items: &[&syn::Item], module: bool) {
        let mut imported = BTreeSet::new();
        for item in items {
            if let syn::Item::Use(item) = item {
                use_bound_names(&item.tree, None, &mut imported);
            }
        }
        let mut decl_items = type_names(items);
        let mut extern_bindings = BTreeMap::new();
        if !self.same_crate {
            for item in items {
                if let syn::Item::ExternCrate(ec) = item {
                    let orig = clean_ident(&ec.ident);
                    if self.target.libs.iter().any(|lib| lib == &orig) {
                        let local = ec
                            .rename
                            .as_ref()
                            .map_or_else(|| orig.clone(), |(_, rename)| clean_ident(rename));
                        decl_items.remove(&local);
                        if local != "_" {
                            extern_bindings.insert(
                                local,
                                Bound {
                                    path: Vec::new(),
                                    follows: false,
                                },
                            );
                        }
                    }
                }
            }
        }
        self.scopes.push(RustScope {
            module: module.then(|| self.module.clone()),
            items: decl_items,
            imported,
            bindings: extern_bindings.clone(),
            ..RustScope::default()
        });
        for _ in 0..4 {
            let mut scope = RustScope {
                bindings: extern_bindings.clone(),
                ..RustScope::default()
            };
            for item in items {
                if let syn::Item::Use(item) = item {
                    self.bind_use(&item.tree, None, item.leading_colon.is_some(), &mut scope);
                }
            }
            let top = self.scopes.last_mut().expect("scope just pushed");
            let settled =
                top.bindings.len() == scope.bindings.len() && top.globs.len() == scope.globs.len();
            top.bindings = scope.bindings;
            top.globs = scope.globs;
            if settled {
                break;
            }
        }
    }
}

/// What a token stream says about a module: the first identifier `name` joined
/// to a `::`, the first string literal that spells a path through `name`, and
/// whether any of `libs` appears.
#[derive(Default)]
struct TokenScan {
    path: Option<proc_macro2::Ident>,
    literal: Option<proc_macro2::Literal>,
    lib: bool,
}

fn scan_tokens(tokens: proc_macro2::TokenStream, name: &str, libs: &[String]) -> TokenScan {
    use proc_macro2::TokenTree;
    let flat: Vec<TokenTree> = tokens.into_iter().collect();
    let colon = |token: Option<&TokenTree>| matches!(token, Some(TokenTree::Punct(punct)) if punct.as_char() == ':');
    let mut scan = TokenScan::default();
    for (at, token) in flat.iter().enumerate() {
        match token {
            TokenTree::Group(group) => {
                let inner = scan_tokens(group.stream(), name, libs);
                scan.lib |= inner.lib;
                if scan.path.is_none() {
                    scan.path = inner.path;
                }
                if scan.literal.is_none() {
                    scan.literal = inner.literal;
                }
            }
            TokenTree::Ident(ident) => {
                let text = ident.to_string();
                let text = text.strip_prefix("r#").unwrap_or(&text);
                scan.lib |= libs.iter().any(|lib| lib == text);
                let joined = colon(flat.get(at + 1)) && colon(flat.get(at + 2))
                    || at >= 2 && colon(flat.get(at - 1)) && colon(flat.get(at - 2))
                    || at >= 1
                        && matches!(flat.get(at - 1), Some(TokenTree::Ident(prev)) if prev == "mod");
                if text == name && joined && scan.path.is_none() {
                    scan.path = Some(ident.clone());
                }
            }
            TokenTree::Literal(literal) => {
                let text = literal.to_string();
                let spelled = text
                    .strip_prefix('"')
                    .and_then(|text| text.strip_suffix('"'))
                    .is_some_and(|value| {
                        let parts: Vec<&str> = value.split("::").collect();
                        parts.len() > 1
                            && parts.contains(&name)
                            && parts.iter().all(|part| {
                                rust_identifier(part)
                                    || *part == "crate"
                                    || *part == "self"
                                    || *part == "super"
                            })
                    });
                if spelled && scan.literal.is_none() {
                    scan.literal = Some(literal.clone());
                }
            }
            TokenTree::Punct(_) => {}
        }
    }
    scan
}

/// Standard macros whose arguments are comma-separated expressions.
const EXPRESSION_MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "print",
    "println",
    "eprint",
    "eprintln",
    "format",
    "format_args",
    "write",
    "writeln",
    "panic",
    "todo",
    "unimplemented",
    "unreachable",
    "dbg",
    "vec",
];

/// Whether a `use` subtree under the module re-exports it as itself, as in
/// `pub use crate::old::{self}`.
fn use_tree_reexports_self(tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Name(name) => name.ident == "self",
        syn::UseTree::Group(group) => group.items.iter().any(use_tree_reexports_self),
        _ => false,
    }
}

impl<'ast> syn::visit::Visit<'ast> for RustVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        for attribute in &node.attrs {
            self.visit_attribute(attribute);
        }
        self.visit_visibility(&node.vis);
        if let Some((_, items)) = &node.content {
            self.module.push(clean_ident(&node.ident));
            let refs: Vec<&syn::Item> = items.iter().collect();
            self.open(&refs, true);
            for item in items {
                self.visit_item(item);
            }
            self.scopes.pop();
            self.module.pop();
        }
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        let items: Vec<&syn::Item> = node
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            })
            .collect();
        self.open(&items, false);
        syn::visit::visit_block(self, node);
        self.scopes.pop();
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        let public = !matches!(node.vis, syn::Visibility::Inherited);
        self.check_use(&node.tree, None, node.leading_colon.is_some(), public);
    }

    fn visit_path(&mut self, node: &'ast syn::Path) {
        self.check_path(node);
        syn::visit::visit_path(self, node);
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        for attribute in &node.attrs {
            self.visit_attribute(attribute);
        }
        match &node.qself {
            Some(qself) => {
                self.visit_type(&qself.ty);
                self.check_segments(&node.path, qself.position);
                for segment in &node.path.segments {
                    self.visit_path_arguments(&segment.arguments);
                }
            }
            None => self.visit_path(&node.path),
        }
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        match &node.qself {
            Some(qself) => {
                self.visit_type(&qself.ty);
                self.check_segments(&node.path, qself.position);
                for segment in &node.path.segments {
                    self.visit_path_arguments(&segment.arguments);
                }
            }
            None => self.visit_path(&node.path),
        }
    }

    fn visit_vis_restricted(&mut self, node: &'ast syn::VisRestricted) {
        self.check_segments(&node.path, node.path.segments.len());
    }

    fn visit_attribute(&mut self, node: &'ast syn::Attribute) {
        if let syn::Meta::List(list) = &node.meta {
            let libs: &[String] = if self.same_crate {
                &[]
            } else {
                self.target.libs
            };
            let scan = scan_tokens(list.tokens.clone(), self.target.name, libs);
            let at = match (scan.path, scan.literal) {
                (Some(ident), _) if libs.is_empty() || scan.lib => {
                    Some(ident.span().byte_range().start)
                }
                (_, Some(literal)) => Some(literal.span().byte_range().start),
                _ => None,
            };
            if let Some(at) = at {
                let shown = node.path().segments.last().map_or_else(
                    || "attribute".to_owned(),
                    |segment| format!("#[{}]", segment.ident),
                );
                self.reviews.push((
                    at + self.offset,
                    shown,
                    format!(
                        "attribute names `{}` in its tokens; attributes are not rewritten",
                        self.target.name
                    ),
                ));
            }
        }
        syn::visit::visit_attribute(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        self.visit_path(&node.path);
        // The standard macros that take expressions are parsed as such, so
        // their paths are found like any other.
        let segments: Vec<String> = node
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let standard = match segments.as_slice() {
            [name] => EXPRESSION_MACROS.contains(&name.as_str()),
            [krate, name] => {
                matches!(krate.as_str(), "std" | "core" | "alloc")
                    && EXPRESSION_MACROS.contains(&name.as_str())
            }
            _ => false,
        };
        if standard
            && let Ok(arguments) = node.parse_body_with(
                syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated,
            )
        {
            for argument in &arguments {
                self.visit_expr(argument);
            }
            return;
        }
        let libs: &[String] = if self.same_crate {
            &[]
        } else {
            self.target.libs
        };
        let scan = scan_tokens(node.tokens.clone(), self.target.name, libs);
        let mention = match (scan.path, scan.literal) {
            (Some(ident), _) if libs.is_empty() || scan.lib => {
                Some(ident.span().byte_range().start + self.offset)
            }
            (_, Some(literal)) => Some(literal.span().byte_range().start + self.offset),
            _ => None,
        };
        if let Some(start) = mention {
            let shown = node.path.segments.last().map_or_else(
                || "macro".to_owned(),
                |segment| format!("{}!", segment.ident),
            );
            self.reviews.push((
                start,
                shown,
                format!(
                    "macro tokens name `{}::`; macros are not rewritten",
                    self.target.name
                ),
            ));
        }
    }
}

impl Planner<'_> {
    /// The Cargo package around OLD: its crate roots, library name and the
    /// target paths its manifest names.
    fn rust_roots(&self) -> RustTree {
        let mut dir = parent_dir(&self.old).to_owned();
        loop {
            let manifest = join_dir(&dir, "Cargo.toml");
            if let Ok(text) =
                justless_core::text::read_regular_to_string(&self.ws.root.join(&manifest))
                && let Ok(document) = text.parse::<toml_edit::DocumentMut>()
                && document.get("package").is_some()
            {
                return self.package_roots(&dir, &manifest, &text, &document);
            }
            if dir.is_empty() {
                break;
            }
            dir = parent_dir(&dir).to_owned();
        }
        // Without a manifest, each `lib.rs` or `main.rs` above OLD is a root.
        let mut roots = Vec::new();
        let mut dir = parent_dir(&self.old).to_owned();
        loop {
            for (name, lib) in [("lib.rs", true), ("main.rs", false)] {
                let file = join_dir(&dir, name);
                if self.before.contains(&file) {
                    roots.push(RustRoot { file, lib });
                }
            }
            if dir.is_empty() {
                break;
            }
            dir = parent_dir(&dir).to_owned();
        }
        RustTree {
            roots,
            ..RustTree::default()
        }
    }

    fn package_roots(
        &self,
        dir: &str,
        manifest: &str,
        text: &str,
        document: &toml_edit::DocumentMut,
    ) -> RustTree {
        let inside = |relative: &str| {
            clean_relative(&relative.replace('\\', "/")).map(|relative| join_dir(dir, &relative))
        };
        let mut roots: Vec<RustRoot> = Vec::new();
        let push = |roots: &mut Vec<RustRoot>, file: String, lib: bool| {
            if self.before.contains(&file) && !roots.iter().any(|root| root.file == file) {
                roots.push(RustRoot { file, lib });
            }
        };
        let mut mentions = Vec::new();
        let mut explicit = Vec::new();
        let lib_path = document
            .get("lib")
            .and_then(|lib| lib.get("path"))
            .and_then(|path| path.as_str());
        if let Some(path) = lib_path {
            explicit.push(path.to_owned());
        }
        let lib_file = inside(lib_path.unwrap_or("src/lib.rs"));
        let mut lib_name = None;
        if let Some(file) = lib_file
            && self.before.contains(&file)
        {
            lib_name = document
                .get("lib")
                .and_then(|lib| lib.get("name"))
                .and_then(|name| name.as_str())
                .or_else(|| {
                    document
                        .get("package")
                        .and_then(|package| package.get("name"))
                        .and_then(|name| name.as_str())
                })
                .map(|name| name.replace('-', "_"));
            push(&mut roots, file, true);
        }
        for section in ["bin", "test", "example", "bench"] {
            if let Some(tables) = document
                .get(section)
                .and_then(|item| item.as_array_of_tables())
            {
                for table in tables {
                    if let Some(path) = table.get("path").and_then(|path| path.as_str()) {
                        explicit.push(path.to_owned());
                        if let Some(file) = inside(path) {
                            push(&mut roots, file, false);
                        }
                    }
                }
            }
        }
        let build = document
            .get("package")
            .and_then(|package| package.get("build"))
            .and_then(|build| build.as_str())
            .unwrap_or("build.rs");
        for fixed in ["src/main.rs", build] {
            if let Some(file) = inside(fixed) {
                push(&mut roots, file, false);
            }
        }
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let auto: Vec<String> = self
            .before
            .iter()
            .filter_map(|file| {
                let relative = file.strip_prefix(&prefix)?;
                let parts = segments(relative);
                let rust = relative.ends_with(".rs");
                let root = match parts.as_slice() {
                    ["src", "bin", _] | ["tests", _] | ["examples", _] | ["benches", _] => rust,
                    ["src", "bin", _, "main.rs"] | ["examples", _, "main.rs"] => true,
                    _ => false,
                };
                root.then(|| file.clone())
            })
            .collect();
        for file in auto {
            push(&mut roots, file, false);
        }
        for path in explicit {
            if inside(&path).as_deref() == Some(self.old.as_str()) {
                let line = text
                    .lines()
                    .position(|line| line.contains(&path))
                    .map_or(1, |at| at + 1);
                mentions.push((manifest.to_owned(), line, path));
            }
        }
        let mut deps = BTreeSet::new();
        let mut tables: Vec<&toml_edit::Item> =
            ["dependencies", "dev-dependencies", "build-dependencies"]
                .iter()
                .filter_map(|key| document.get(key))
                .collect();
        if let Some(targets) = document.get("target").and_then(|item| item.as_table_like()) {
            for (_, target) in targets.iter() {
                for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(table) = target.get(key) {
                        tables.push(table);
                    }
                }
            }
        }
        for table in tables {
            if let Some(table) = table.as_table_like() {
                deps.extend(table.iter().map(|(name, _)| name.replace('-', "_")));
            }
        }
        let package_name = document
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(|name| name.as_str())
            .map(str::to_owned);
        RustTree {
            package_dir: Some(dir.to_owned()),
            package_name,
            roots,
            lib_name,
            manifest_mentions: mentions,
            deps,
            ..RustTree::default()
        }
    }

    /// Resolves which Cargo packages in the workspace depend on `def_pkg_dir`
    /// (directly via `path` or through root `[workspace.dependencies]`), and
    /// under which Rust crate identifier(s) each package imports it.
    fn rust_workspace_dependents(
        &self,
        def_pkg_dir: Option<&str>,
        def_pkg_name: Option<&str>,
        def_lib_name: &str,
    ) -> BTreeMap<String, Vec<String>> {
        let mut ws_deps: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
        if let Ok(root_text) =
            justless_core::text::read_regular_to_string(&self.ws.root.join("Cargo.toml"))
            && let Ok(root_doc) = root_text.parse::<toml_edit::DocumentMut>()
            && let Some(table) = root_doc
                .get("workspace")
                .and_then(|ws| ws.get("dependencies"))
                .and_then(|deps| deps.as_table_like())
        {
            for (dep_key, item) in table.iter() {
                let pkg = item
                    .get("package")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let resolved_path = item
                    .get("path")
                    .and_then(|v| v.as_str())
                    .and_then(|raw| join_relative("", &raw.replace('\\', "/")));
                ws_deps.insert(dep_key.to_owned(), (pkg, resolved_path));
            }
        }

        let mut packages: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for manifest in self
            .before
            .iter()
            .filter(|file| file_name(file) == "Cargo.toml")
        {
            let Ok(text) =
                justless_core::text::read_regular_to_string(&self.ws.root.join(manifest))
            else {
                continue;
            };
            let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
                continue;
            };
            if doc.get("package").is_none() {
                continue;
            }
            let pkg_dir = parent_dir(manifest).to_owned();
            if def_pkg_dir == Some(pkg_dir.as_str()) {
                packages.insert(pkg_dir, vec![def_lib_name.to_owned()]);
                continue;
            }
            let mut crate_names = Vec::new();
            let mut tables: Vec<&toml_edit::Item> =
                ["dependencies", "dev-dependencies", "build-dependencies"]
                    .iter()
                    .filter_map(|key| doc.get(key))
                    .collect();
            if let Some(targets) = doc.get("target").and_then(|item| item.as_table_like()) {
                for (_, target) in targets.iter() {
                    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                        if let Some(table) = target.get(key) {
                            tables.push(table);
                        }
                    }
                }
            }
            for table in tables {
                let Some(table) = table.as_table_like() else {
                    continue;
                };
                for (dep_key, item) in table.iter() {
                    let renamed_pkg = item.get("package").and_then(|v| v.as_str());
                    let is_ws = item
                        .get("workspace")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let direct_path = item
                        .get("path")
                        .and_then(|v| v.as_str())
                        .and_then(|raw| join_relative(&pkg_dir, &raw.replace('\\', "/")));

                    let (resolved_path, ws_renamed) = if direct_path.is_some() {
                        (direct_path, false)
                    } else if is_ws {
                        let lookup_key = renamed_pkg.unwrap_or(dep_key);
                        if let Some((ws_pkg, ws_path)) = ws_deps.get(lookup_key) {
                            (ws_path.clone(), ws_pkg.is_some())
                        } else {
                            (None, false)
                        }
                    } else {
                        (None, false)
                    };

                    let matches_target = match (def_pkg_dir, resolved_path.as_deref()) {
                        (Some(target_dir), Some(dep_dir)) => target_dir == dep_dir,
                        (Some(_), None) if is_ws => {
                            let effective = renamed_pkg.unwrap_or(dep_key);
                            def_pkg_name.is_some_and(|name| name == effective)
                        }
                        _ => false,
                    };
                    if matches_target {
                        let crate_ident = if renamed_pkg.is_some() || ws_renamed {
                            dep_key.replace('-', "_")
                        } else {
                            def_lib_name.to_owned()
                        };
                        if !crate_names.contains(&crate_ident) {
                            crate_names.push(crate_ident);
                        }
                    }
                }
            }
            packages.insert(pkg_dir, crate_names);
        }
        packages
    }

    fn rust_owning_package<'a>(
        packages: &'a BTreeMap<String, Vec<String>>,
        file: &str,
    ) -> Option<&'a Vec<String>> {
        let mut dir = parent_dir(file);
        loop {
            if let Some(names) = packages.get(dir) {
                return Some(names);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent_dir(dir);
        }
    }

    /// Every crate's module tree, following `mod` items from each root.
    fn rust_tree(&self) -> RustTree {
        let mut tree = self.rust_roots();
        for index in 0..tree.roots.len() {
            let mut queue = std::collections::VecDeque::from([(
                tree.roots[index].file.clone(),
                Vec::<String>::new(),
                true,
            )]);
            let mut seen = BTreeSet::new();
            while let Some((file, module, mod_rs)) = queue.pop_front() {
                if !seen.insert(file.clone()) {
                    continue;
                }
                tree.units
                    .entry(file.clone())
                    .or_default()
                    .push((index, module.clone()));
                let Some(source) = self.read(&file) else {
                    continue;
                };
                let Ok(ast) = justless_syntax::rust_syntax::parse_file(&source.text) else {
                    continue;
                };
                let offset = rust_offset(&source.text, &ast);
                let mut mods = Vec::new();
                collect_rust_mods(
                    &ast.items,
                    &mut Vec::new(),
                    true,
                    &source.text,
                    offset,
                    &mut mods,
                );
                let base = if mod_rs {
                    parent_dir(&file).to_owned()
                } else {
                    file.strip_suffix(".rs").unwrap_or(&file).to_owned()
                };
                for item in mods {
                    let inline_dir = join_dir(&base, &item.inline.join("/"));
                    let options: Vec<String> = match &item.path_attr {
                        Some((_, value)) => {
                            let from = if item.inline.is_empty() {
                                parent_dir(&file)
                            } else {
                                inline_dir.as_str()
                            };
                            join_relative(from, &value.replace('\\', "/"))
                                .into_iter()
                                .collect()
                        }
                        None => vec![
                            join_dir(&inline_dir, &format!("{}.rs", item.name)),
                            join_dir(&inline_dir, &format!("{}/mod.rs", item.name)),
                        ],
                    };
                    let Some(child) = options
                        .into_iter()
                        .find(|option| self.before.contains(option))
                    else {
                        continue;
                    };
                    let mut child_module = module.clone();
                    child_module.extend(item.inline.iter().cloned());
                    child_module.push(item.name.clone());
                    let child_mod_rs = item.path_attr.is_some() || file_name(&child) == "mod.rs";
                    queue.push_back((child.clone(), child_module.clone(), child_mod_rs));
                    tree.decls.push(RustDecl {
                        root: index,
                        parent: file.clone(),
                        child,
                        name: item.name,
                        ident: item.ident,
                        path_attr: item.path_attr,
                        inline: item.inline,
                        module: child_module,
                        public: item.public,
                        inline_public: item.inline_public,
                    });
                }
            }
        }
        tree
    }

    /// Whether `self.old` <-> `self.new` is a Rust 2018+ module layout toggle
    /// between `<dir>/<name>/mod.rs` and `<dir>/<name>.rs` (same module name
    /// and parent module).
    fn is_rust_mod_rs_toggle(&self) -> bool {
        let old_is_mod = file_name(&self.old) == "mod.rs"
            && !parent_dir(&self.old).is_empty()
            && format!("{}.rs", parent_dir(&self.old)) == self.new;
        let new_is_mod = file_name(&self.new) == "mod.rs"
            && !parent_dir(&self.new).is_empty()
            && self.old.strip_suffix(".rs") == Some(parent_dir(&self.new));
        old_is_mod || new_is_mod
    }

    fn rust_is_edition_2015(&self) -> bool {
        let mut dir = parent_dir(&self.old).to_owned();
        loop {
            let manifest = join_dir(&dir, "Cargo.toml");
            if let Ok(text) =
                justless_core::text::read_regular_to_string(&self.ws.root.join(&manifest))
                && let Ok(document) = text.parse::<toml_edit::DocumentMut>()
                && let Some(package) = document.get("package")
            {
                return package
                    .get("edition")
                    .and_then(|item| item.as_str())
                    .is_some_and(|ed| ed == "2015");
            }
            if dir.is_empty() {
                break;
            }
            dir = parent_dir(&dir).to_owned();
        }
        false
    }

    /// Renames a Rust module within its directory, toggles `foo/mod.rs` <->
    /// `foo.rs`, or rewrites the `#[path]` attributes that load it. A move that
    /// would change the module tree is refused.
    fn plan_rust(&mut self) -> Result<()> {
        let mod_rs_toggle = self.is_rust_mod_rs_toggle();
        for path in [&self.old, &self.new] {
            let forbidden = matches!(file_name(path), "lib.rs" | "main.rs" | "build.rs")
                || (file_name(path) == "mod.rs" && !mod_rs_toggle);
            ensure!(
                !forbidden,
                "{path} is a crate root or a mod.rs file; moving it changes the module tree, which justless move does not rewrite. Move it by hand."
            );
        }
        let tree = self.rust_tree();
        let decls: Vec<&RustDecl> = tree
            .decls
            .iter()
            .filter(|decl| decl.child == self.old)
            .collect();
        let same_dir = parent_dir(&self.old) == parent_dir(&self.new);
        let dependents = self
            .old_source
            .as_ref()
            .map(|source| rust_dependents(&source.text))
            .unwrap_or_default();
        let moves_dir_dependents = !same_dir
            && (!dependents.children.is_empty()
                || !dependents.path_attrs.is_empty()
                || dependents.includes > 0);
        for (manifest, line, path) in &tree.manifest_mentions {
            self.review.push(Review {
                file: manifest.clone(),
                line: *line,
                specifier: path.clone(),
                reason: "Cargo.toml names the moved file as a target path; update it by hand"
                    .to_owned(),
            });
        }
        if !decls.is_empty() && decls.iter().all(|decl| decl.path_attr.is_some()) {
            let mut seen = BTreeSet::new();
            for decl in &decls {
                if let Some((range, _)) = &decl.path_attr
                    && seen.insert((decl.parent.clone(), range.start, range.end))
                {
                    self.plan_rust_path_attr(decl, moves_dir_dependents)?;
                }
            }
            return Ok(());
        }
        if mod_rs_toggle {
            ensure!(
                !(file_name(&self.old) == "mod.rs"
                    && !dependents.children.is_empty()
                    && self.rust_is_edition_2015()),
                "{} has child modules ({}) and Cargo.toml sets edition 2015, which requires mod.rs; move it by hand",
                self.old,
                dependents.children.join(", ")
            );
            // Moving between `foo/mod.rs` and `foo.rs` preserves the module path
            // and child `mod` lookup, but changes the file's directory for
            // `include*!` and `#[path]` attributes inside the moved file itself.
            self.flag_rust_moved_dir_literals();
            if let [decl] = decls.as_slice() {
                self.notes.push(format!(
                    "converted Rust module layout for `{}`; parent `mod {};` and crate paths stay unchanged",
                    decl.module.join("::"),
                    decl.name
                ));
            } else if decls.is_empty() {
                self.notes.push(format!(
                    "converted Rust module layout between {} and {}",
                    self.old, self.new
                ));
            } else {
                let parents: Vec<&str> = decls.iter().map(|decl| decl.parent.as_str()).collect();
                bail!(
                    "{} is declared as a module by {} items ({}); justless move converts a Rust module declared once",
                    self.old,
                    decls.len(),
                    parents.join(", ")
                );
            }
            return Ok(());
        }
        match decls.as_slice() {
            [] => {
                ensure!(
                    !moves_dir_dependents,
                    "{} loads modules or files relative to its directory (mod items, #[path] or include!); moving it to another directory would break them. Move it by hand.",
                    self.old
                );
                if tree.roots.iter().any(|root| root.file == self.old) {
                    self.notes.push(format!(
                        "{} is the root of a Cargo target, which takes its name from the file",
                        self.old
                    ));
                } else {
                    self.notes.push(format!(
                        "no mod item in this Cargo package declares {}, so no Rust paths were rewritten",
                        self.old
                    ));
                }
                Ok(())
            }
            [decl] => self.plan_rust_rename(&tree, decl, same_dir, &dependents),
            many => {
                let parents: Vec<&str> = many.iter().map(|decl| decl.parent.as_str()).collect();
                bail!(
                    "{} is declared as a module by {} items ({}); justless move renames a Rust module declared once",
                    self.old,
                    many.len(),
                    parents.join(", ")
                )
            }
        }
    }

    /// Flags `include*!` and `#[path]` attributes inside `self.old` when a
    /// `foo/mod.rs` <-> `foo.rs` conversion changes the file's directory.
    fn flag_rust_moved_dir_literals(&mut self) {
        let Some(source) = self.read(&self.old.clone()) else {
            return;
        };
        let Ok(ast) = justless_syntax::rust_syntax::parse_file(&source.text) else {
            return;
        };
        let mut visitor = LiteralPaths {
            text: &source.text,
            offset: rust_offset(&source.text, &ast),
            inline: Vec::new(),
            found: Vec::new(),
            dynamic: Vec::new(),
        };
        syn::visit::Visit::visit_file(&mut visitor, &ast);
        let old = self.old.clone();
        for (at, value, kind, _inline) in visitor.found {
            let reason = match kind {
                LiteralPathKind::PathAttr | LiteralPathKind::CfgPathAttr => {
                    "#[path] inside the moved file resolves from its directory, which changed between mod.rs and <name>.rs; check it by hand"
                }
                LiteralPathKind::Include => {
                    "include! inside the moved file resolves from its directory, which changed between mod.rs and <name>.rs; check it by hand"
                }
            };
            self.flag(&old, line_of(&source.text, at), &value, reason);
        }
        for (at, shown, _literals, is_path_attr) in visitor.dynamic {
            let reason = if is_path_attr {
                "macro-constructed #[path] inside the moved file resolves from its directory, which changed; check it by hand"
            } else {
                "macro-constructed include! inside the moved file resolves from its directory, which changed; check it by hand"
            };
            self.flag(&old, line_of(&source.text, at), &shown, reason);
        }
    }

    /// A module loaded with `#[path = "…"]`: only the literal changes.
    fn plan_rust_path_attr(&mut self, decl: &RustDecl, moves_dir_dependents: bool) -> Result<()> {
        ensure!(
            decl.inline.is_empty(),
            "{} is loaded by #[path] inside an inline module in {}; move it by hand",
            self.old,
            decl.parent
        );
        ensure!(
            !moves_dir_dependents,
            "{} loads modules or files relative to its directory (mod items, #[path] or include!); moving it to another directory would break them. Move it by hand.",
            self.old
        );
        let Some((content, value)) = &decl.path_attr else {
            return Ok(());
        };
        let source = self
            .read(&decl.parent)
            .with_context(|| format!("read {}", decl.parent))?;
        ensure!(
            source.text.get(content.clone()) == Some(value.as_str()),
            "the #[path] literal in {} uses escapes; move {} by hand",
            decl.parent,
            self.old
        );
        let from = parent_dir(&decl.parent);
        let spec = relative_spec(from, &self.new);
        let new_value = spec.strip_prefix("./").unwrap_or(&spec).to_owned();
        ensure!(
            join_relative(from, &new_value).as_deref() == Some(self.new.as_str())
                && !new_value.contains(['"', '\\']),
            "cannot express {} as a #[path] from {}",
            self.new,
            decl.parent
        );
        self.edit(&source, content.clone(), new_value);
        Ok(())
    }

    /// A module declared by `mod old;`: renamed in place, with every path that
    /// names it.
    fn plan_rust_rename(
        &mut self,
        tree: &RustTree,
        decl: &RustDecl,
        same_dir: bool,
        dependents: &RustDependents,
    ) -> Result<()> {
        let dir = parent_dir(&self.old).to_owned();
        ensure!(
            same_dir,
            "{} is the Rust module `{}`, declared by `mod {};` in {}. Moving it to another directory changes the module tree, which justless move does not rewrite: rename it within {}, or load it with #[path = \"…\"] first",
            self.old,
            decl.name,
            decl.name,
            decl.parent,
            if dir.is_empty() {
                "the workspace root"
            } else {
                dir.as_str()
            }
        );
        ensure!(
            dependents.children.is_empty(),
            "{} declares child modules ({}) in {}/, which would not move with it; move them by hand",
            self.old,
            dependents.children.join(", "),
            self.old.strip_suffix(".rs").unwrap_or(&self.old)
        );
        let new_name = file_name(&self.new)
            .strip_suffix(".rs")
            .unwrap_or_default()
            .to_owned();
        ensure!(
            rust_identifier(&new_name),
            "{} would name the module `{new_name}`, which is not a usable Rust identifier",
            self.new
        );
        ensure!(
            !tree.deps.contains(&new_name) && !PRELUDE_CRATES.contains(&new_name.as_str()),
            "`{new_name}` is also the name of a crate this package uses, so a module of that name would make its paths ambiguous; move refused"
        );
        let conflict = join_dir(&dir, &format!("{new_name}/mod.rs"));
        ensure!(
            !self.before.contains(&conflict),
            "{conflict} exists, so `mod {new_name};` would be ambiguous; move refused"
        );
        let parent = self
            .read(&decl.parent)
            .with_context(|| format!("read {}", decl.parent))?;
        let parent_ast = justless_syntax::rust_syntax::parse_file(&parent.text)
            .map_err(|error| anyhow::anyhow!("parse {}: {error}", decl.parent))?;
        let siblings = items_at(&parent_ast.items, &decl.inline).unwrap_or_default();
        let refs: Vec<&syn::Item> = siblings.iter().collect();
        let mut taken: BTreeSet<String> = type_names(&refs).into_keys().collect();
        for item in siblings {
            if let syn::Item::Use(item) = item {
                use_bound_names(&item.tree, None, &mut taken);
            }
        }
        ensure!(
            !taken.contains(&new_name),
            "{} already has an item named `{new_name}` beside `mod {}`; move refused",
            decl.parent,
            decl.name
        );
        if dependents.path_attrs.iter().any(|&inline| inline) {
            self.flag(
                &self.old.clone(),
                1,
                "#[path]",
                "a #[path] inside an inline module resolves from the module's own name, which changes; check it by hand",
            );
        }
        self.edit(&parent, decl.ident.clone(), new_name.clone());

        let lib = tree.roots[decl.root]
            .lib
            .then_some(tree.lib_name.as_deref())
            .flatten();
        let public_path = decl.public
            && decl.inline_public
            && (1..decl.module.len()).all(|depth| {
                let prefix = &decl.module[..depth];
                tree.decls
                    .iter()
                    .find(|other| other.root == decl.root && other.module.as_slice() == prefix)
                    .is_none_or(|anc| anc.public && anc.inline_public)
            });
        if public_path && let Some(lib) = lib {
            let reason = format!(
                "public module of library `{lib}`: code outside this workspace that names `{lib}::{}` must change too",
                decl.module.join("::")
            );
            let line = line_of(&parent.text, decl.ident.start);
            self.flag(
                &decl.parent,
                line,
                &format!("pub mod {}", decl.name),
                reason,
            );
        }
        let known: BTreeSet<Vec<String>> = tree
            .decls
            .iter()
            .filter(|other| other.root == decl.root)
            .map(|other| other.module.clone())
            .collect();
        let ws_packages = lib.map(|lib_name| {
            self.rust_workspace_dependents(
                tree.package_dir.as_deref(),
                tree.package_name.as_deref(),
                lib_name,
            )
        });
        let all_rust = self.files_of(Family::Rust);
        let mut same_crate_files = Vec::new();
        let mut external_crate_files = Vec::new();
        for file in all_rust {
            let unit = tree
                .units
                .get(&file)
                .and_then(|units| units.iter().find(|(root, _)| *root == decl.root));
            if let Some((_, module)) = unit {
                same_crate_files.push((file, module.clone()));
            } else if lib.is_some() {
                external_crate_files.push(file);
            }
        }

        // Pass 1: files inside the defining crate itself.
        let mut reexported_externally = decl.public && !public_path;
        let same_target = RustTarget {
            module: &decl.module,
            name: &decl.name,
            new_name: &new_name,
            libs: &[],
            public_path,
            reexported_externally: false,
            known: &known,
            shared_name: tree.deps.contains(&decl.name),
        };
        for (file, module) in same_crate_files {
            let Some(source) = self.read(&file) else {
                continue;
            };
            if !source.text.contains(decl.name.as_str()) {
                continue;
            }
            let Ok(ast) = justless_syntax::rust_syntax::parse_file(&source.text) else {
                self.flag(
                    &file,
                    1,
                    &decl.name,
                    "does not parse, so its paths to the module were not checked",
                );
                continue;
            };
            let mut visitor = RustVisitor {
                text: &source.text,
                offset: rust_offset(&source.text, &ast),
                target: &same_target,
                same_crate: true,
                module,
                scopes: Vec::new(),
                edits: Vec::new(),
                reviews: Vec::new(),
            };
            let items: Vec<&syn::Item> = ast.items.iter().collect();
            visitor.open(&items, true);
            for item in &ast.items {
                syn::visit::Visit::visit_item(&mut visitor, item);
            }
            let RustVisitor { edits, reviews, .. } = visitor;
            for (range, new) in edits {
                self.edit(&source, range, new);
            }
            for (at, specifier, reason) in reviews {
                if reason.contains("re-exports the module") {
                    reexported_externally = true;
                }
                self.flag(&file, line_of(&source.text, at), &specifier, reason);
            }
        }

        // Pass 2: external crates in the workspace (same-package bins/tests/examples
        // and sibling Cargo workspace crates that depend on this library).
        if let Some(lib_name) = lib
            && (public_path || reexported_externally)
        {
            let fallback_libs = vec![lib_name.to_owned()];
            for file in external_crate_files {
                let effective_libs: &[String] = match ws_packages
                    .as_ref()
                    .and_then(|pkgs| Self::rust_owning_package(pkgs, &file))
                {
                    Some(names) if names.is_empty() => continue,
                    Some(names) => names.as_slice(),
                    None => fallback_libs.as_slice(),
                };
                let Some(source) = self.read(&file) else {
                    continue;
                };
                if !source.text.contains(decl.name.as_str()) {
                    continue;
                }
                let Ok(ast) = justless_syntax::rust_syntax::parse_file(&source.text) else {
                    if effective_libs
                        .iter()
                        .any(|crate_ident| source.text.contains(crate_ident.as_str()))
                    {
                        self.flag(
                            &file,
                            1,
                            &decl.name,
                            "does not parse, so its cross-crate paths to the moved module were not checked",
                        );
                    }
                    continue;
                };
                let ext_target = RustTarget {
                    module: &decl.module,
                    name: &decl.name,
                    new_name: &new_name,
                    libs: effective_libs,
                    public_path,
                    reexported_externally,
                    known: &known,
                    shared_name: tree.deps.contains(&decl.name),
                };
                let mut visitor = RustVisitor {
                    text: &source.text,
                    offset: rust_offset(&source.text, &ast),
                    target: &ext_target,
                    same_crate: false,
                    module: Vec::new(),
                    scopes: Vec::new(),
                    edits: Vec::new(),
                    reviews: Vec::new(),
                };
                let items: Vec<&syn::Item> = ast.items.iter().collect();
                visitor.open(&items, true);
                for item in &ast.items {
                    syn::visit::Visit::visit_item(&mut visitor, item);
                }
                let RustVisitor { edits, reviews, .. } = visitor;
                for (range, new) in edits {
                    self.edit(&source, range, new);
                }
                for (at, specifier, reason) in reviews {
                    self.flag(&file, line_of(&source.text, at), &specifier, reason);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiteralPathKind {
    PathAttr,
    CfgPathAttr,
    Include,
}

/// Collects unquoted string literals from a Rust token stream (e.g. inside
/// `concat!(...)` or `#[path = concat!(...)]`).
fn collect_rust_token_strings(tokens: proc_macro2::TokenStream, out: &mut Vec<String>) {
    use proc_macro2::TokenTree;
    for token in tokens {
        match token {
            TokenTree::Group(group) => collect_rust_token_strings(group.stream(), out),
            TokenTree::Literal(literal) => {
                if let Ok(parsed) = syn::parse_str::<syn::LitStr>(&literal.to_string()) {
                    out.push(parsed.value());
                }
            }
            _ => {}
        }
    }
}

/// String arguments of `include!`-family macros and `#[path]` / `#[cfg_attr(..., path = ...)]`
/// values on `mod` items in one Rust file, including macro-constructed forms.
struct LiteralPaths<'a> {
    text: &'a str,
    offset: usize,
    inline: Vec<String>,
    found: Vec<(usize, String, LiteralPathKind, Vec<String>)>,
    /// `(offset, display_specifier, extracted_string_literals, is_path_attr)`
    dynamic: Vec<(usize, String, Vec<String>, bool)>,
}

impl LiteralPaths<'_> {
    fn inspect_mod_attrs(&mut self, attrs: &[syn::Attribute]) {
        for attribute in attrs {
            if attribute.path().is_ident("path") {
                if let syn::Meta::NameValue(meta) = &attribute.meta {
                    match &meta.value {
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(literal),
                            ..
                        }) => {
                            let span = literal.span().byte_range();
                            if let Some(raw) = self
                                .text
                                .get(span.start + self.offset..span.end + self.offset)
                                && let (Some(open), Some(close)) = (raw.find('"'), raw.rfind('"'))
                                && open < close
                            {
                                self.found.push((
                                    span.start + self.offset + open + 1,
                                    literal.value(),
                                    LiteralPathKind::PathAttr,
                                    self.inline.clone(),
                                ));
                            }
                        }
                        other => {
                            let mut strings = Vec::new();
                            let ts = quote_expr_tokens(other, self.text, self.offset);
                            collect_rust_token_strings(ts, &mut strings);
                            let start =
                                syn::spanned::Spanned::span(other).byte_range().start + self.offset;
                            self.dynamic
                                .push((start, "#[path = …]".to_owned(), strings, true));
                        }
                    }
                }
            } else if attribute.path().is_ident("cfg_attr")
                && let Ok(nested) = attribute.parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
            {
                for meta in nested.iter().skip(1) {
                    if let syn::Meta::NameValue(nv) = meta
                        && nv.path.is_ident("path")
                    {
                        match &nv.value {
                            syn::Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Str(literal),
                                ..
                            }) => {
                                let start = literal.span().byte_range().start + self.offset;
                                self.found.push((
                                    start,
                                    literal.value(),
                                    LiteralPathKind::CfgPathAttr,
                                    self.inline.clone(),
                                ));
                            }
                            other => {
                                let mut strings = Vec::new();
                                let ts = quote_expr_tokens(other, self.text, self.offset);
                                collect_rust_token_strings(ts, &mut strings);
                                let start = syn::spanned::Spanned::span(other).byte_range().start
                                    + self.offset;
                                self.dynamic.push((
                                    start,
                                    "#[cfg_attr(..., path = …)]".to_owned(),
                                    strings,
                                    true,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
}

fn quote_expr_tokens(expr: &syn::Expr, text: &str, offset: usize) -> proc_macro2::TokenStream {
    let range = syn::spanned::Spanned::span(expr).byte_range();
    text.get(range.start + offset..range.end + offset)
        .and_then(|slice| slice.parse::<proc_macro2::TokenStream>().ok())
        .unwrap_or_default()
}

impl<'ast> syn::visit::Visit<'ast> for LiteralPaths<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        match &node.content {
            None => {
                self.inspect_mod_attrs(&node.attrs);
            }
            Some((_, items)) => {
                self.inline.push(clean_ident(&node.ident));
                for item in items {
                    self.visit_item(item);
                }
                self.inline.pop();
            }
        }
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let mac_name = node
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string());
        let include = mac_name
            .as_deref()
            .is_some_and(|name| matches!(name, "include" | "include_str" | "include_bytes"));
        if !include {
            return;
        }
        if let Ok(literal) = node.parse_body::<syn::LitStr>() {
            let start = literal.span().byte_range().start + self.offset;
            self.found
                .push((start, literal.value(), LiteralPathKind::Include, Vec::new()));
        } else {
            let mut strings = Vec::new();
            collect_rust_token_strings(node.tokens.clone(), &mut strings);
            let start = syn::spanned::Spanned::span(&node.path).byte_range().start + self.offset;
            let shown = format!("{}!(…)", mac_name.as_deref().unwrap_or("include"));
            self.dynamic.push((start, shown, strings, false));
        }
    }
}

impl Planner<'_> {
    /// Lists `include!`-family macros and `#[path]` attributes in Rust files
    /// that name the moved file and that the plan does not already rewrite.
    fn plan_literal_paths(&mut self) {
        let name = file_name(&self.old).to_owned();
        let old_stem = name.strip_suffix(".rs").unwrap_or(&name).to_owned();
        for file in self.files_of(Family::Rust) {
            if file == self.old {
                continue;
            }
            let Some(source) = self.read(&file) else {
                continue;
            };
            let maybe_dynamic = (source.text.contains("path") || source.text.contains("include"))
                && !old_stem.is_empty()
                && source.text.contains(old_stem.as_str());
            if !source.text.contains(name.as_str()) && !maybe_dynamic {
                continue;
            }
            let Ok(ast) = justless_syntax::rust_syntax::parse_file(&source.text) else {
                continue;
            };
            let mut visitor = LiteralPaths {
                text: &source.text,
                offset: rust_offset(&source.text, &ast),
                inline: Vec::new(),
                found: Vec::new(),
                dynamic: Vec::new(),
            };
            syn::visit::Visit::visit_file(&mut visitor, &ast);
            let dir = parent_dir(&file).to_owned();
            let stem = file.strip_suffix(".rs").unwrap_or(&file).to_owned();
            for (at, value, kind, inline) in visitor.found {
                let value = value.replace('\\', "/");
                let is_path_attr = matches!(
                    kind,
                    LiteralPathKind::PathAttr | LiteralPathKind::CfgPathAttr
                );
                let bases = if is_path_attr && !inline.is_empty() {
                    vec![
                        join_dir(&dir, &inline.join("/")),
                        join_dir(&stem, &inline.join("/")),
                    ]
                } else {
                    vec![dir.clone()]
                };
                let names_old = bases
                    .iter()
                    .any(|base| join_relative(base, &value).as_deref() == Some(self.old.as_str()));
                let rewritten = self
                    .files
                    .get(&file)
                    .is_some_and(|planned| planned.edits.iter().any(|edit| edit.bytes.start == at));
                if names_old && !rewritten {
                    let reason = match kind {
                        LiteralPathKind::PathAttr => "#[path] names the moved file; not rewritten",
                        LiteralPathKind::CfgPathAttr => {
                            "conditional #[cfg_attr(..., path = ...)] names the moved file; not rewritten"
                        }
                        LiteralPathKind::Include => {
                            "include! names the moved file; macros are not rewritten"
                        }
                    };
                    self.flag(&file, line_of(&source.text, at), &value, reason);
                }
            }
            for (at, shown, literals, is_path_attr) in visitor.dynamic {
                let joined = literals.concat().replace('\\', "/");
                let mentions_old = literals.iter().any(|lit| {
                    let norm = lit.replace('\\', "/");
                    norm == name || norm.ends_with(&format!("/{name}")) || norm == self.old
                }) || joined.ends_with(&format!("/{name}"))
                    || joined == name
                    || joined.ends_with(&self.old);
                if mentions_old {
                    let reason = if is_path_attr {
                        "macro-constructed #[path] may name the moved file; not rewritten"
                    } else {
                        "macro-constructed include! path may name the moved file; not rewritten"
                    };
                    self.flag(&file, line_of(&source.text, at), &shown, reason);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------

/// `text` with `edits`, sorted and disjoint, replaced, and each change's
/// span before and after. Every edit's bytes must still hold its old text.
fn splice(file: &str, text: &str, edits: &[Edit]) -> Result<(String, Vec<Change>)> {
    let mut out = String::with_capacity(text.len());
    let mut changes = Vec::with_capacity(edits.len());
    let mut at = 0;
    for edit in edits {
        ensure!(
            edit.bytes.start >= at
                && edit.bytes.end <= text.len()
                && text.is_char_boundary(edit.bytes.start)
                && text.is_char_boundary(edit.bytes.end)
                && text[edit.bytes.clone()] == edit.old,
            "{file}:{} no longer holds `{}`; move aborted with 0 files changed",
            edit.line,
            edit.old
        );
        out.push_str(&text[at..edit.bytes.start]);
        let start = out.len();
        out.push_str(&edit.new);
        changes.push(Change {
            before: edit.bytes.clone(),
            after: start..out.len(),
        });
        at = edit.bytes.end;
    }
    out.push_str(&text[at..]);
    Ok((out, changes))
}

/// Refuses an edit that leaves a file its parser accepted unparseable.
fn gate(root: &Path, file: &str, before: &str, after: &str, changes: &[Change]) -> Result<()> {
    if let Some(Verdict::Introduced {
        problem,
        parsed_before: true,
        ..
    }) = syntax_check::judge(root, file, Some(before), after, changes, true)
    {
        bail!(
            "move aborted with 0 files changed: rewriting imports would leave {file} unparseable: {}",
            syntax_check::located(file, after, &problem)
        );
    }
    Ok(())
}

/// Renames `from` to `to`, failing rather than replacing anything at `to`.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        // A file system without the flag gets the checked rename.
        Err(error) if error == Errno::INVAL || error == Errno::NOSYS || error == Errno::NOTSUP => {
            move_checked(from, to)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    move_checked(from, to)
}

fn move_checked(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(error) => Err(error),
    }
}

/// What the apply step changed, so a failure can put it back.
#[derive(Default)]
struct Undo {
    created: Vec<PathBuf>,
    moved: Option<(PathBuf, PathBuf)>,
    written: Vec<(PathBuf, Vec<u8>, String)>,
}

impl Undo {
    /// Restores every written file, moves the file back and removes the
    /// directories the move created, returning what could not be undone.
    fn rollback(self) -> Vec<String> {
        let mut errors = Vec::new();
        for (path, original, name) in self.written.into_iter().rev() {
            if justless_core::text::read_regular(&path).is_ok_and(|bytes| bytes == original) {
                continue;
            }
            if let Err(error) = crate::source::write_rename_bytes(&path, &original, None) {
                errors.push(format!("restore {name}: {error:#}"));
            }
        }
        if let Some((new, old)) = self.moved
            && let Err(error) = move_no_replace(&new, &old)
        {
            errors.push(format!(
                "move {} back to {}: {error}",
                new.display(),
                old.display()
            ));
        }
        for dir in self.created.iter().rev() {
            match fs::remove_dir(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                Err(error) => errors.push(format!("remove {}: {error}", dir.display())),
            }
        }
        errors
    }
}

/// One file's bytes before and after its edits, ready to write.
struct Prepared {
    name: String,
    path: PathBuf,
    original: Vec<u8>,
    edited: Vec<u8>,
}

/// Applies `plan` under the edit lock. Returns each edited file's new
/// revision, by its path after the move.
pub fn apply_move(workspace: &Workspace, plan: &MovePlan) -> Result<BTreeMap<String, String>> {
    workspace.prepare_state()?;
    let _lock = lock_state(&workspace.state.join("edit.lock"))?;
    let old_path = workspace.root.join(&plan.old);
    let new_path = workspace.root.join(&plan.new);
    check_old(workspace, &plan.old)?;
    let missing =
        check_new(workspace, &plan.new, &plan.new).context("move aborted with 0 files changed")?;
    let old_bytes = justless_core::text::read_regular(&old_path)
        .with_context(|| format!("read {}", plan.old))?;
    ensure!(
        digest(&old_bytes) == plan.old_digest && old_bytes == plan.old_bytes,
        "stale plan: {} changed since the move was planned; move aborted with 0 files changed",
        plan.old
    );

    // Phase 1: every check and edit in memory before anything changes.
    let mut prepared = Vec::with_capacity(plan.files.len());
    let mut revisions = BTreeMap::new();
    for file in &plan.files {
        let final_name = plan.final_path(file).to_owned();
        let bytes = if file.moved {
            old_bytes.clone()
        } else {
            let path = workspace.source_path(&file.path).with_context(|| {
                format!(
                    "{} is no longer a workspace file; move aborted with 0 files changed",
                    file.path
                )
            })?;
            justless_core::text::read_regular(&path)
                .with_context(|| format!("read {}", file.path))?
        };
        ensure!(
            digest(&bytes) == file.digest && bytes == file.original.as_bytes(),
            "stale plan: {} changed since the move was planned; move aborted with 0 files changed",
            file.path
        );
        let text = file.original.clone();
        let (edited, changes) = splice(&file.path, &text, &file.edits)?;
        gate(&workspace.root, &final_name, &text, &edited, &changes)?;
        revisions.insert(
            final_name.clone(),
            crate::source::revision_for(&final_name, edited.as_bytes()),
        );
        prepared.push(Prepared {
            path: workspace.root.join(&final_name),
            name: final_name,
            original: text.into_bytes(),
            edited: edited.into_bytes(),
        });
    }

    // Phase 2: create the parents, move the file and write each edit.
    let mut undo = Undo::default();
    let result = (|| -> Result<()> {
        for dir in &missing {
            let path = workspace.root.join(dir);
            fs::create_dir(&path).with_context(|| format!("create {dir}"))?;
            undo.created.push(path);
        }
        move_no_replace(&old_path, &new_path)
            .with_context(|| format!("move {} to {}", plan.old, plan.new))?;
        undo.moved = Some((new_path.clone(), old_path.clone()));
        for item in &prepared {
            // Recorded first, so a write that fails halfway is restored too.
            undo.written
                .push((item.path.clone(), item.original.clone(), item.name.clone()));
            crate::source::write_rename_bytes(&item.path, &item.edited, Some(&item.original))
                .with_context(|| format!("write {}", item.name))?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let moved = undo.moved.is_some();
        let errors = undo.rollback();
        if errors.is_empty() {
            let back = if moved {
                format!("; moved {} back to {}", plan.new, plan.old)
            } else {
                String::new()
            };
            return Err(error.context(format!(
                "move failed and was rolled back: every file holds its original bytes{back}; new directories removed"
            )));
        }
        return Err(error.context(format!(
            "move failed and rollback was incomplete: {}",
            errors.join("; ")
        )));
    }
    Ok(revisions)
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

/// The plan or, with `revisions`, the applied move as compact text.
pub fn render(plan: &MovePlan, revisions: Option<&BTreeMap<String, String>>) -> String {
    let tag = if revisions.is_some() {
        "move"
    } else {
        "move dry-run"
    };
    let total = plan.total_edits();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{tag}] {} -> {} ({} · {}, {}{})",
        display_path(&plan.old),
        display_path(&plan.new),
        plan.language,
        plural(plan.files.len(), "file", "files"),
        plural(total, "edit", "edits"),
        if revisions.is_some() { "" } else { " planned" }
    );
    for dir in &plan.created_dirs {
        let _ = writeln!(out, "creates {}/", display_path(dir));
    }
    for file in &plan.files {
        let name = plan.final_path(file);
        let moved = if file.moved { " (moved)" } else { "" };
        let shown = display_path(name);
        match revisions.and_then(|revisions| revisions.get(name)) {
            Some(revision) => {
                let _ = writeln!(out, "{shown}{moved} · rev {revision}");
            }
            None => {
                let _ = writeln!(out, "{shown}{moved}");
            }
        }
        for edit in &file.edits {
            let _ = writeln!(
                out,
                "  L{}: {} → {}",
                edit.line,
                display_path(&edit.old),
                display_path(&edit.new)
            );
        }
    }
    if !plan.review.is_empty() {
        let _ = writeln!(out, "needs_manual_review ({}):", plan.review.len());
        for item in &plan.review {
            let _ = writeln!(
                out,
                "  {}:{} {}: {}",
                display_path(&item.file),
                item.line,
                display_path(&item.specifier),
                display_path(&item.reason)
            );
        }
    }
    for note in &plan.notes {
        let _ = writeln!(out, "note: {}", display_path(note));
    }
    out
}

/// The plan or applied move as JSON.
pub fn plan_json(plan: &MovePlan, revisions: Option<&BTreeMap<String, String>>) -> Value {
    let files: Vec<Value> = plan
        .files
        .iter()
        .map(|file| {
            let name = plan.final_path(file);
            let edits: Vec<Value> = file
                .edits
                .iter()
                .map(|edit| {
                    json!({
                        "line": edit.line,
                        "start": edit.bytes.start,
                        "end": edit.bytes.end,
                        "old": edit.old,
                        "new": edit.new,
                    })
                })
                .collect();
            let mut value = json!({ "path": name, "edits": edits });
            if file.moved {
                value["moved_from"] = json!(plan.old);
            }
            if let Some(revision) = revisions.and_then(|revisions| revisions.get(name)) {
                value["revision"] = json!(revision);
            }
            value
        })
        .collect();
    let review: Vec<Value> = plan
        .review
        .iter()
        .map(|item| {
            json!({
                "file": item.file,
                "line": item.line,
                "specifier": item.specifier,
                "reason": item.reason,
            })
        })
        .collect();
    json!({
        "dry_run": revisions.is_none(),
        "old": plan.old,
        "new": plan.new,
        "language": plan.language,
        "import_rewriting": plan.rewriting,
        "created_dirs": plan.created_dirs,
        "files": files,
        "total_edits": plan.total_edits(),
        "needs_manual_review": review,
        "notes": plan.notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn workspace(files: &[(&str, &str)]) -> (TempDir, Workspace) {
        let dir = TempDir::new().unwrap();
        for (path, body) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let workspace = Workspace::discover(Some(dir.path())).unwrap();
        (dir, workspace)
    }

    /// Every file under `root` outside `.justless`, with its bytes, and every
    /// directory.
    fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if name == ".justless" {
                    continue;
                }
                if path.is_dir() {
                    found.insert(format!("{name}/"), Vec::new());
                    stack.push(path);
                } else {
                    found.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        found
    }

    fn set(files: &[&str]) -> BTreeSet<String> {
        files.iter().map(|file| (*file).to_owned()).collect()
    }

    fn edits_of(plan: &MovePlan, file: &str) -> Vec<(usize, String, String)> {
        plan.files
            .iter()
            .find(|planned| plan.final_path(planned) == file)
            .map(|planned| {
                planned
                    .edits
                    .iter()
                    .map(|edit| (edit.line, edit.old.clone(), edit.new.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn relative_paths_are_the_shortest_spelling() {
        assert_eq!(relative_spec("src", "src/a"), "./a");
        assert_eq!(relative_spec("src/x", "lib/y"), "../../lib/y");
        assert_eq!(relative_spec("src", "src"), ".");
        assert_eq!(relative_spec("src/a", "src"), "..");
        assert_eq!(relative_spec("", "a/b"), "./a/b");
        assert_eq!(join_relative("src/x", "../y"), Some("src/y".to_owned()));
        assert_eq!(join_relative("src", "./a/./b"), Some("src/a/b".to_owned()));
        assert_eq!(join_relative("src", "../../y"), None);
        assert_eq!(clean_relative("./a/b"), Some("a/b".to_owned()));
        assert_eq!(clean_relative("a/../b"), None);
        assert_eq!(clean_relative("/etc/passwd"), None);
    }

    #[test]
    fn reserved_directories_are_refused_at_any_depth() {
        assert!(reject_reserved("src/a.ts", "src/a.ts").is_ok());
        assert!(reject_reserved(".git/config", "x").is_err());
        assert!(reject_reserved("vendor/lib/.git/HEAD", "x").is_err());
        assert!(reject_reserved("a/.justless/state", "x").is_err());
        assert!(reject_reserved("a/.GIT/x", "x").is_err());
        assert!(reject_reserved("a/.github/x", "x").is_ok());
    }

    #[test]
    fn script_specifiers_resolve_like_node_and_typescript() {
        let files = set(&[
            "src/a.ts",
            "src/b.tsx",
            "src/dir/index.ts",
            "src/d.d.ts",
            "src/e.mts",
            "src/plain",
        ]);
        let found = |dir: &str, spec: &str| resolve_script(&files, dir, spec);
        assert_eq!(
            found("src", "./a"),
            Some(("src/a.ts".into(), ScriptStyle::Extensionless))
        );
        assert_eq!(
            found("src", "./a.ts"),
            Some(("src/a.ts".into(), ScriptStyle::Exact))
        );
        assert_eq!(
            found("src", "./a.js"),
            Some(("src/a.ts".into(), ScriptStyle::Substituted))
        );
        assert_eq!(
            found("src", "./b.jsx"),
            Some(("src/b.tsx".into(), ScriptStyle::Substituted))
        );
        assert_eq!(
            found("src", "./e.mjs"),
            Some(("src/e.mts".into(), ScriptStyle::Substituted))
        );
        assert_eq!(
            found("src", "./dir"),
            Some(("src/dir/index.ts".into(), ScriptStyle::Directory))
        );
        assert_eq!(
            found("src", "./dir/"),
            Some(("src/dir/index.ts".into(), ScriptStyle::Directory))
        );
        assert_eq!(
            found("src/dir", "."),
            Some(("src/dir/index.ts".into(), ScriptStyle::Directory))
        );
        assert_eq!(
            found("src", "./d"),
            Some(("src/d.d.ts".into(), ScriptStyle::Extensionless))
        );
        assert_eq!(
            found("src", "./plain"),
            Some(("src/plain".into(), ScriptStyle::Exact))
        );
        assert_eq!(found("src", "./missing"), None);
        assert_eq!(found("src", "../../x"), None);

        let spell = script_specifier;
        assert_eq!(
            spell("lib", "src/a.ts", ScriptStyle::Substituted, "./a.js"),
            "../src/a.js"
        );
        assert_eq!(
            spell("src", "src/b.tsx", ScriptStyle::Substituted, "./b.jsx"),
            "./b.jsx"
        );
        assert_eq!(
            spell("src", "src/e.mts", ScriptStyle::Substituted, "./e.mjs"),
            "./e.mjs"
        );
        assert_eq!(
            spell("src", "lib/x/index.ts", ScriptStyle::Directory, "./dir/"),
            "../lib/x/"
        );
        assert_eq!(
            spell("src", "lib/x/index.ts", ScriptStyle::Directory, "./dir"),
            "../lib/x"
        );
        assert_eq!(
            spell("src", "lib/x/main.ts", ScriptStyle::Directory, "./dir"),
            "../lib/x/main"
        );
        assert_eq!(
            spell("src", "src/d.d.ts", ScriptStyle::Extensionless, "./old"),
            "./d"
        );
    }

    #[test]
    fn script_specifiers_skip_comments_strings_and_templates_with_substitutions() {
        let text = "import a from './a';\n// import b from './b';\nconst c = './c';\nconst d = require(`./d`);\nconst e = import(`./${name}`);\njest.mock('./f');\nexport * from \"./g\";\n";
        let specs = script_specifiers(Grammar::TypeScript, text);
        let found: Vec<(&str, bool)> = specs
            .iter()
            .map(|spec| (spec.value.as_str(), spec.load))
            .collect();
        assert_eq!(
            found,
            [("./a", true), ("./d", true), ("./f", false), ("./g", true)]
        );
        assert_eq!(&text[specs[0].content.clone()], "./a");
    }

    #[test]
    fn python_lookup_prefers_packages_then_modules_then_namespaces() {
        let files = set(&[
            "pkg/__init__.py",
            "pkg/mod.py",
            "ns/inner.py",
            "both.py",
            "both/__init__.py",
        ]);
        let hit = |parts: &[&str]| py_lookup(&files, "", parts);
        assert_eq!(
            hit(&["pkg"]),
            Some(PyHit {
                file: Some("pkg/__init__.py".into()),
                dir: Some("pkg".into()),
            })
        );
        assert_eq!(
            hit(&["pkg", "mod"]),
            Some(PyHit {
                file: Some("pkg/mod.py".into()),
                dir: None,
            })
        );
        assert_eq!(
            hit(&["ns"]),
            Some(PyHit {
                file: None,
                dir: Some("ns".into()),
            })
        );
        assert_eq!(
            hit(&["both"]).and_then(|found| found.file),
            Some("both/__init__.py".into())
        );
        assert_eq!(hit(&["missing"]), None);
        assert!(py_identifier("snake_case"));
        assert!(!py_identifier("class"));
        assert!(!py_identifier("kebab-case"));
    }

    #[test]
    fn go_internal_directories_limit_their_importers() {
        assert_eq!(go_internal_scope("a/internal/b"), Some("a".into()));
        assert_eq!(go_internal_scope("internal/x"), Some(String::new()));
        assert_eq!(go_internal_scope("a/b"), None);
        assert_eq!(
            go_internal_scope("a/internal/b/internal/c"),
            Some("a/internal/b".into())
        );
    }

    #[test]
    fn rust_paths_resolve_through_scopes_globs_and_shadowing() {
        let (_dir, ws) = workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "mod old;\nmod a;\nmod b;\nmod c;\nmod d;\nmod prelude;\n",
            ),
            ("src/old.rs", "pub fn f() {}\n"),
            (
                "src/c.rs",
                "use crate::old;\n\npub fn g() {\n    old::f();\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use super::old as aliased;\n\n    #[test]\n    fn t() {\n        old::f();\n        super::old::f();\n        aliased::f();\n    }\n}\n",
            ),
            (
                "src/d.rs",
                "use crate::prelude::*;\n\npub fn h() {\n    old::f();\n}\n",
            ),
            ("src/prelude.rs", "pub use crate::old;\n"),
            (
                "src/a.rs",
                "mod old {\n    pub fn f() {}\n}\n\npub fn g() {\n    old::f();\n    crate::old::f();\n}\n",
            ),
            (
                "src/b.rs",
                "use crate::*;\n\npub fn h() {\n    old::f();\n}\n\nfn k() {\n    use crate::old as o;\n    o::f();\n    let old = 1;\n    let _ = old;\n}\n",
            ),
        ]);
        let plan = plan_move(&ws, "src/old.rs", "src/renamed.rs", true).unwrap();
        assert_eq!(
            edits_of(&plan, "src/lib.rs"),
            [(1, "old".into(), "renamed".into())]
        );
        // `old::f()` in a.rs names its own inline module, which stays.
        assert_eq!(
            edits_of(&plan, "src/a.rs"),
            [(7, "old".into(), "renamed".into())]
        );
        assert_eq!(
            edits_of(&plan, "src/b.rs"),
            [
                (4, "old".into(), "renamed".into()),
                (8, "old".into(), "renamed".into()),
            ]
        );
        // A test module reaches the module through `use super::*`, and
        // `super::old` through its parent's import.
        let renamed = |line: usize| (line, "old".to_owned(), "renamed".to_owned());
        assert_eq!(
            edits_of(&plan, "src/c.rs"),
            [
                renamed(1),
                renamed(4),
                renamed(10),
                renamed(14),
                renamed(15)
            ]
        );
        // A re-export is rewritten and listed; a glob through it is listed.
        assert_eq!(edits_of(&plan, "src/prelude.rs"), [renamed(1)]);
        assert!(edits_of(&plan, "src/d.rs").is_empty());
        let review: Vec<(&str, usize)> = plan
            .review
            .iter()
            .map(|item| (item.file.as_str(), item.line))
            .collect();
        assert_eq!(review, [("src/d.rs", 4), ("src/prelude.rs", 1)]);
    }

    #[test]
    fn a_caller_changed_after_planning_aborts_with_nothing_changed() {
        let (dir, ws) = workspace(&[
            ("src/old.ts", "export const a = 1;\n"),
            ("src/main.ts", "import { a } from './old';\n"),
        ]);
        let plan = plan_move(&ws, "src/old.ts", "lib/new.ts", true).unwrap();
        assert_eq!(plan.total_edits(), 1);
        fs::write(
            dir.path().join("src/main.ts"),
            "import { a } from './old';\n// edited\n",
        )
        .unwrap();
        let before = snapshot(dir.path());
        let error = format!("{:#}", apply_move(&ws, &plan).unwrap_err());
        assert!(error.contains("stale plan: src/main.ts"), "{error}");
        assert!(error.contains("0 files changed"), "{error}");
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn a_moved_file_changed_after_planning_aborts_with_nothing_changed() {
        let (dir, ws) = workspace(&[("src/old.ts", "export const a = 1;\n")]);
        let plan = plan_move(&ws, "src/old.ts", "src/new.ts", true).unwrap();
        fs::write(dir.path().join("src/old.ts"), "export const a = 2;\n").unwrap();
        let before = snapshot(dir.path());
        let error = format!("{:#}", apply_move(&ws, &plan).unwrap_err());
        assert!(error.contains("stale plan: src/old.ts"), "{error}");
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn a_destination_created_after_planning_aborts_with_nothing_changed() {
        let (dir, ws) = workspace(&[("src/old.ts", "export const a = 1;\n")]);
        let plan = plan_move(&ws, "src/old.ts", "src/new.ts", true).unwrap();
        fs::write(dir.path().join("src/new.ts"), "taken\n").unwrap();
        let before = snapshot(dir.path());
        let error = format!("{:#}", apply_move(&ws, &plan).unwrap_err());
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn an_edit_that_breaks_the_parse_is_refused_before_anything_changes() {
        let (dir, ws) = workspace(&[
            ("src/old.ts", "export const a = 1;\n"),
            (
                "src/main.ts",
                "import { a } from './old';\nexport const b = a;\n",
            ),
        ]);
        let mut plan = plan_move(&ws, "src/old.ts", "lib/new.ts", true).unwrap();
        let main = plan
            .files
            .iter_mut()
            .find(|file| file.path == "src/main.ts")
            .unwrap();
        main.edits[0].new = "x' +".to_owned();
        let before = snapshot(dir.path());
        let error = format!("{:#}", apply_move(&ws, &plan).unwrap_err());
        assert!(error.contains("unparseable"), "{error}");
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn splice_refuses_text_that_moved_under_an_edit() {
        let edit = Edit {
            bytes: 0..3,
            line: 1,
            old: "abc".into(),
            new: "xyz".into(),
        };
        let (text, changes) = splice("f", "abcdef", std::slice::from_ref(&edit)).unwrap();
        assert_eq!(text, "xyzdef");
        assert_eq!(changes[0].after, 0..3);
        assert!(splice("f", "abXdef", &[edit]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_restores_every_file_and_removes_new_directories() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, ws) = workspace(&[
            (
                "src/old.ts",
                "import { c } from './c';\nexport const a = c;\n",
            ),
            ("src/c.ts", "export const c = 1;\n"),
            ("src/a_caller.ts", "import { a } from './old';\n"),
            ("src/z_caller.ts", "import { a } from './old';\n"),
        ]);
        let plan = plan_move(&ws, "src/old.ts", "lib/deep/new.ts", true).unwrap();
        assert_eq!(plan.files.len(), 3);
        let locked = dir.path().join("src/z_caller.ts");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::OpenOptions::new().write(true).open(&locked).is_ok() {
            // Running as root: permissions do not stop the write.
            return;
        }
        let before = snapshot(dir.path());
        let error = format!("{:#}", apply_move(&ws, &plan).unwrap_err());
        assert!(error.contains("rolled back"), "{error}");
        assert!(
            error.contains("moved lib/deep/new.ts back to src/old.ts"),
            "{error}"
        );
        assert_eq!(snapshot(dir.path()), before);
        assert!(!dir.path().join("lib").exists());
    }

    #[test]
    fn tsconfig_path_aliases_and_baseurl_rewrite_when_uniquely_verified() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let files = [
            (
                "tsconfig.json",
                concat!(
                    "{\n",
                    "  \"compilerOptions\": {\n",
                    "    \"baseUrl\": \".\",\n",
                    "    \"paths\": {\n",
                    "      \"@/*\": [\"./src/*\"],\n",
                    "      \"@fixed\": [\"src/old/util.ts\"],\n",
                    "      \"@multi/*\": [\"src/*\", \"fallback/*\"],\n",
                    "      \"@/shadowed/*\": [\"other/*\"]\n",
                    "    }\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            ("src/old/util.ts", "export const u = 1;\n"),
            (
                "src/app.ts",
                concat!(
                    "import { u as u1 } from '@/old/util';\n",
                    "import { u as u2 } from \"@/old/util.js\";\n",
                    "import { u as u3 } from '@/old/util.ts';\n",
                    "import { u as u4 } from '@/old/util?raw';\n",
                    "import { u as u5 } from 'src/old/util';\n",
                    "export const all = [u1, u2, u3, u4, u5];\n",
                ),
            ),
            (
                "src/manual.ts",
                concat!(
                    "import { u as f } from '@fixed';\n",
                    "import { u as m } from '@multi/old/util';\n",
                    "export const both = [f, m];\n",
                ),
            ),
        ];
        for (path, body) in files {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();

        // 1. Deterministic rewrite of verified wildcard paths & baseUrl; fixed/multi stay in review.
        let plan = plan_move(&ws, "src/old/util.ts", "src/new/util.ts", true).unwrap();
        let review_specs: Vec<&str> = plan.review.iter().map(|r| r.specifier.as_str()).collect();
        assert_eq!(review_specs, ["@fixed", "@multi/old/util"]);
        apply_move(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("src/app.ts")).unwrap(),
            concat!(
                "import { u as u1 } from '@/new/util';\n",
                "import { u as u2 } from \"@/new/util.js\";\n",
                "import { u as u3 } from '@/new/util.ts';\n",
                "import { u as u4 } from '@/new/util?raw';\n",
                "import { u as u5 } from 'src/new/util';\n",
                "export const all = [u1, u2, u3, u4, u5];\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/manual.ts")).unwrap(),
            concat!(
                "import { u as f } from '@fixed';\n",
                "import { u as m } from '@multi/old/util';\n",
                "export const both = [f, m];\n",
            )
        );

        // 2. Round-trip verification refuses to rewrite when destination would be shadowed by a
        //    more specific alias (`@/shadowed/*` -> `other/*`) or leaves the alias root (`lib/`).
        let shadowed = plan_move(&ws, "src/new/util.ts", "src/shadowed/util.ts", true).unwrap();
        assert!(
            edits_of(&shadowed, "src/app.ts")
                .iter()
                .all(|(_, old, _)| !old.starts_with("@/")),
            "shadowed @/* alias must not be rewritten: {:?}",
            edits_of(&shadowed, "src/app.ts")
        );
        assert!(
            shadowed
                .review
                .iter()
                .any(|r| r.file == "src/app.ts" && r.specifier == "@/new/util"),
            "{:?}",
            shadowed.review
        );

        let outside = plan_move(&ws, "src/new/util.ts", "lib/util.ts", true).unwrap();
        assert!(
            edits_of(&outside, "src/app.ts")
                .iter()
                .all(|(_, old, _)| !old.starts_with("@/")),
            "destination outside src/* must not rewrite @/*: {:?}",
            edits_of(&outside, "src/app.ts")
        );
        assert!(
            outside
                .review
                .iter()
                .any(|r| r.file == "src/app.ts" && r.specifier == "@/new/util"),
            "{:?}",
            outside.review
        );
    }

    #[test]
    fn vue_svelte_and_astro_scripts_rewrite_imports_under_syntax_gate_and_rollback() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let files = [
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"paths": {"@/*": ["./src/*"]}}}"#,
            ),
            ("src/old/util.ts", "export const u = 42;\n"),
            (
                "src/shared/fmt.ts",
                "export const fmt = (n: number) => `${n}`;\n",
            ),
            (
                "src/App.vue",
                concat!(
                    "<template>\n",
                    "  <p>{{ u }}</p>\n",
                    "</template>\n",
                    "<script setup lang=\"ts\">\n",
                    "import { u } from './old/util';\n",
                    "import { u as uAlias } from '@/old/util';\n",
                    "export const total = u + uAlias;\n",
                    "</script>\n",
                ),
            ),
            (
                "src/Widget.svelte",
                concat!(
                    "<script lang=\"ts\">\n",
                    "import { u } from './old/util';\n",
                    "import { fmt } from './shared/fmt';\n",
                    "export let label = fmt(u);\n",
                    "</script>\n",
                    "<span>{label}</span>\n",
                ),
            ),
            (
                "src/Page.astro",
                concat!(
                    "---\n",
                    "import { u } from './old/util';\n",
                    "---\n",
                    "<div>{u}</div>\n",
                    "<script>\n",
                    "import { u as clientU } from '@/old/util';\n",
                    "console.log(clientU);\n",
                    "</script>\n",
                ),
            ),
        ];
        for (path, body) in files {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();

        // 1. Moving a TS utility rewrites both relative & alias imports in .vue/.svelte/.astro.
        let plan = plan_move(&ws, "src/old/util.ts", "src/new/util.ts", true).unwrap();
        assert!(plan.review.is_empty(), "{:?}", plan.review);
        apply_move(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("src/App.vue")).unwrap(),
            concat!(
                "<template>\n",
                "  <p>{{ u }}</p>\n",
                "</template>\n",
                "<script setup lang=\"ts\">\n",
                "import { u } from './new/util';\n",
                "import { u as uAlias } from '@/new/util';\n",
                "export const total = u + uAlias;\n",
                "</script>\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/Widget.svelte")).unwrap(),
            concat!(
                "<script lang=\"ts\">\n",
                "import { u } from './new/util';\n",
                "import { fmt } from './shared/fmt';\n",
                "export let label = fmt(u);\n",
                "</script>\n",
                "<span>{label}</span>\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/Page.astro")).unwrap(),
            concat!(
                "---\n",
                "import { u } from './new/util';\n",
                "---\n",
                "<div>{u}</div>\n",
                "<script>\n",
                "import { u as clientU } from '@/new/util';\n",
                "console.log(clientU);\n",
                "</script>\n",
            )
        );

        // 2. Moving a component itself rewrites its own relative imports.
        let sfc_plan = plan_move(&ws, "src/Widget.svelte", "src/ui/Widget.svelte", true).unwrap();
        apply_move(&ws, &sfc_plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/ui/Widget.svelte")).unwrap(),
            concat!(
                "<script lang=\"ts\">\n",
                "import { u } from '../new/util';\n",
                "import { fmt } from '../shared/fmt';\n",
                "export let label = fmt(u);\n",
                "</script>\n",
                "<span>{label}</span>\n",
            )
        );

        // 3. Syntax gate refuses an edit that breaks an SFC <script> block with 0 files changed.
        let mut broken = plan_move(&ws, "src/new/util.ts", "src/final/util.ts", true).unwrap();
        let vue = broken
            .files
            .iter_mut()
            .find(|f| f.path == "src/App.vue")
            .unwrap();
        vue.edits[0].new = "x' + (".to_owned();
        let before = snapshot(&root);
        let err = format!("{:#}", apply_move(&ws, &broken).unwrap_err());
        assert!(err.contains("unparseable"), "{err}");
        assert!(err.contains("src/App.vue:5:"), "{err}");
        assert_eq!(snapshot(&root), before);
    }

    #[test]
    fn alias_index_directory_rewrites_and_unconfigured_alias_stays_in_review() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, body) in [
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"paths": {"@/*": ["src/*"]}}}"#,
            ),
            ("src/widgets/index.ts", "export const w = 1;\n"),
            (
                "src/app.ts",
                "import { w } from '@/widgets';\nimport * as w2 from '@/widgets/';\nexport const x = [w, w2];\n",
            ),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();
        let plan = plan_move(&ws, "src/widgets/index.ts", "src/parts/index.ts", true).unwrap();
        assert!(plan.review.is_empty(), "{:?}", plan.review);
        apply_move(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/app.ts")).unwrap(),
            "import { w } from '@/parts';\nimport * as w2 from '@/parts/';\nexport const x = [w, w2];\n"
        );

        // Without tsconfig.json, implicit `@/` alias must remain in manual review.
        fs::remove_file(root.join("tsconfig.json")).unwrap();
        let no_cfg = plan_move(&ws, "src/parts/index.ts", "src/ui/index.ts", true).unwrap();
        assert!(edits_of(&no_cfg, "src/app.ts").is_empty());
        assert!(
            no_cfg
                .review
                .iter()
                .any(|r| r.file == "src/app.ts" && r.specifier == "@/parts"),
            "{:?}",
            no_cfg.review
        );
    }

    #[test]
    fn python_relative_imports_up_down_incoming_outgoing_and_shadowed_package() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, body) in [
            ("pkg/__init__.py", ""),
            ("pkg/top.py", "y = 2\n"),
            ("pkg/sub/__init__.py", ""),
            ("pkg/sub/sibling.py", "x = 1\n"),
            (
                "pkg/sub/a.py",
                concat!(
                    "from .sibling import x\n",
                    "from . import sibling\n",
                    "from ..top import y\n",
                    "\n",
                    "def foo():\n",
                    "    return x + sibling.x + y\n",
                ),
            ),
            (
                "pkg/sub/caller.py",
                concat!(
                    "import importlib\n",
                    "from . import a\n",
                    "from .a import foo\n",
                    "\n",
                    "dyn = importlib.import_module(\".a\", __package__)\n",
                    "val = a.foo() + foo()\n",
                ),
            ),
            ("pkg/other/__init__.py", ""),
            (
                "pkg/other/caller2.py",
                concat!(
                    "from ..sub.a import foo\n",
                    "from ..sub import a as mod_a\n",
                    "\n",
                    "val = foo() + mod_a.foo()\n",
                ),
            ),
            (
                "pkg/root_caller.py",
                concat!(
                    "from .sub.a import foo\n",
                    "from .sub import a\n",
                    "\n",
                    "val = foo() + a.foo()\n",
                ),
            ),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();

        // 1. Move UP (`pkg/sub/a.py -> pkg/b.py`): both incoming & outgoing relative imports update,
        //    and relative `importlib.import_module(".a", ...)` is flagged for manual review.
        let up_plan = plan_move(&ws, "pkg/sub/a.py", "pkg/b.py", true).unwrap();
        assert!(
            up_plan
                .review
                .iter()
                .any(|r| r.file == "pkg/sub/caller.py" && r.specifier == ".a"),
            "{:?}",
            up_plan.review
        );
        apply_move(&ws, &up_plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("pkg/b.py")).unwrap(),
            concat!(
                "from .sub.sibling import x\n",
                "from .sub import sibling\n",
                "from .top import y\n",
                "\n",
                "def foo():\n",
                "    return x + sibling.x + y\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/sub/caller.py")).unwrap(),
            concat!(
                "import importlib\n",
                "from .. import b as a\n",
                "from ..b import foo\n",
                "\n",
                "dyn = importlib.import_module(\".a\", __package__)\n",
                "val = a.foo() + foo()\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/other/caller2.py")).unwrap(),
            concat!(
                "from ..b import foo\n",
                "from .. import b as mod_a\n",
                "\n",
                "val = foo() + mod_a.foo()\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/root_caller.py")).unwrap(),
            concat!(
                "from .b import foo\n",
                "from . import b as a\n",
                "\n",
                "val = foo() + a.foo()\n",
            )
        );

        // 2. Move DOWN (`pkg/b.py -> pkg/sub/b.py`): outgoing `.top` -> `..top`, `.sub.sibling` -> `.sibling`,
        //    `.sub` -> `.`, and incoming in `pkg/root_caller.py` update cleanly.
        let down_plan = plan_move(&ws, "pkg/b.py", "pkg/sub/b.py", true).unwrap();
        apply_move(&ws, &down_plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("pkg/sub/b.py")).unwrap(),
            concat!(
                "from .sibling import x\n",
                "from . import sibling\n",
                "from ..top import y\n",
                "\n",
                "def foo():\n",
                "    return x + sibling.x + y\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/root_caller.py")).unwrap(),
            concat!(
                "from .sub.b import foo\n",
                "from .sub import b as a\n",
                "\n",
                "val = foo() + a.foo()\n",
            )
        );

        // 3. PEP 420 namespace package (no `__init__.py`): moving DEEPER within `ns/` preserves anchor
        //    and rewrites `.sibling` -> `..sibling`, while moving OUT to `other/` flags for manual review.
        for (path, body) in [
            ("ns/sibling.py", "x = 1\n"),
            ("ns/a.py", "from .sibling import x\nval = x\n"),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ns_down = plan_move(&ws, "ns/a.py", "ns/deep/a.py", true).unwrap();
        assert!(ns_down.review.is_empty(), "{:?}", ns_down.review);
        apply_move(&ws, &ns_down).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("ns/deep/a.py")).unwrap(),
            "from ..sibling import x\nval = x\n"
        );

        let ns_out = plan_move(&ws, "ns/deep/a.py", "other/a.py", true).unwrap();
        assert!(edits_of(&ns_out, "other/a.py").is_empty());
        assert!(
            ns_out
                .review
                .iter()
                .any(|r| r.file == "other/a.py" && r.specifier == "..sibling"),
            "{:?}",
            ns_out.review
        );

        // 4. Shadowed namespace directory (`shad/sub.py` shadows `shad/sub/`): must NOT rewrite
        //    `.a` to unimportable `.sub.a`, and must list it under `needs_manual_review`.
        for (path, body) in [
            ("shad/__init__.py", ""),
            ("shad/sub.py", "SHADOW = True\n"),
            ("shad/a.py", "VAL = 1\n"),
            ("shad/use.py", "from .a import VAL\n"),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let shadowed = plan_move(&ws, "shad/a.py", "shad/sub/a.py", true).unwrap();
        assert!(edits_of(&shadowed, "shad/use.py").is_empty());
        assert!(
            shadowed
                .review
                .iter()
                .any(|r| r.file == "shad/use.py" && r.specifier == ".a"),
            "{:?}",
            shadowed.review
        );
    }

    #[test]
    fn go_package_move_aliased_multi_block_external_test_and_non_ident_dir() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, body) in [
            // BOM-prefixed go.mod to exercise BOM handling alongside multi-block & aliased imports.
            ("go.mod", "\u{feff}module example.com/app\n\ngo 1.22\n"),
            (
                "server/server.go",
                "package server\n\nfunc Save() error { return nil }\n",
            ),
            (
                "server/server_test.go",
                concat!(
                    "package server_test\n",
                    "\n",
                    "import (\n",
                    "\t\"testing\"\n",
                    "\n",
                    "\t\"example.com/app/server\"\n",
                    ")\n",
                    "\n",
                    "func TestSave(t *testing.T) { _ = server.Save() }\n",
                ),
            ),
            (
                "cmd/api/main.go",
                concat!(
                    "package main\n",
                    "\n",
                    "import (\n",
                    "\t\"fmt\"\n",
                    "\tsrv \"example.com/app/server\"\n",
                    ")\n",
                    "\n",
                    "func main() { fmt.Println(srv.Save()) }\n",
                ),
            ),
            (
                "cmd/worker/main.go",
                "package main\n\nimport `example.com/app/server`\n\nfunc main() { _ = server.Save() }\n",
            ),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();

        // 1. External `package server_test` in `server/` does NOT prevent moving sole `package server`
        //    file: all three importers (multi-block aliased, external test, raw literal) rewrite cleanly!
        let plan = plan_move(&ws, "server/server.go", "backend/server.go", true).unwrap();
        assert!(plan.review.is_empty(), "{:?}", plan.review);
        apply_move(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("server/server_test.go")).unwrap(),
            concat!(
                "package server_test\n",
                "\n",
                "import (\n",
                "\t\"testing\"\n",
                "\n",
                "\t\"example.com/app/backend\"\n",
                ")\n",
                "\n",
                "func TestSave(t *testing.T) { _ = server.Save() }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("cmd/api/main.go")).unwrap(),
            concat!(
                "package main\n",
                "\n",
                "import (\n",
                "\t\"fmt\"\n",
                "\tsrv \"example.com/app/backend\"\n",
                ")\n",
                "\n",
                "func main() { fmt.Println(srv.Save()) }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("cmd/worker/main.go")).unwrap(),
            "package main\n\nimport `example.com/app/backend`\n\nfunc main() { _ = server.Save() }\n"
        );
        // Unaliased importers exist, so `package server` stays `package server`.
        assert!(
            fs::read_to_string(root.join("backend/server.go"))
                .unwrap()
                .starts_with("package server\n")
        );

        // 2. Moving to a non-identifier directory (`my-service/`) with only aliased importers
        //    keeps `package` and reports an accurate note (never "0 importing file(s)").
        fs::remove_file(root.join("server/server_test.go")).unwrap();
        fs::remove_file(root.join("cmd/worker/main.go")).unwrap();
        fs::write(
            root.join("backend/server.go"),
            "package backend\n\nfunc Save() error { return nil }\n",
        )
        .unwrap();
        let hyphen = plan_move(&ws, "backend/server.go", "my-service/server.go", true).unwrap();
        assert!(
            hyphen
                .notes
                .iter()
                .any(|n| n.contains("not a valid Go package identifier")),
            "{:?}",
            hyphen.notes
        );
        assert!(
            !hyphen.notes.iter().any(|n| n.contains("0 importing")),
            "{:?}",
            hyphen.notes
        );
        apply_move(&ws, &hyphen).unwrap();
        assert!(
            fs::read_to_string(root.join("cmd/api/main.go"))
                .unwrap()
                .contains("srv \"example.com/app/my-service\"")
        );
        assert!(
            fs::read_to_string(root.join("my-service/server.go"))
                .unwrap()
                .starts_with("package backend\n")
        );
    }

    #[test]
    fn rust_move_mod_rs_toggle_path_attrs_and_manual_review_edge_cases() {
        // 1. Sibling rename (`src/foo.rs` -> `src/bar.rs`): `pub mod`, bare `pub use foo as api`,
        //    `use crate::foo::{self, ...}`, `use super::foo`, `use self::foo`, PLUS manual review
        //    for `include_str!`, macro-constructed `include_str!(concat!(...))`, `#[cfg_attr(..., path = ...)]`,
        //    macro-constructed `#[path = concat!(...)]`, and macro-constructed module paths.
        let (dir, ws) = workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub mod foo;\n",
                    "pub mod sibling;\n",
                    "pub mod other;\n",
                    "pub use foo as api;\n",
                    "use self::foo;\n",
                    "use crate::foo::{self, helper};\n",
                    "pub fn top() -> u32 { foo::helper() + helper() }\n",
                ),
            ),
            ("src/foo.rs", "pub fn helper() -> u32 { 1 }\n"),
            (
                "src/sibling.rs",
                "use super::foo;\npub fn call() -> u32 { foo::helper() + super::foo::helper() }\n",
            ),
            (
                "src/other.rs",
                concat!(
                    "macro_rules! invoke { ($($t:tt)*) => {}; }\n",
                    "const RAW: &str = include_str!(\"foo.rs\");\n",
                    "const DYN: &str = include_str!(concat!(\"\", \"foo.rs\"));\n",
                    "#[cfg_attr(unix, path = \"foo.rs\")]\n",
                    "mod cond_mod;\n",
                    "#[path = concat!(\"foo\", \".rs\")]\n",
                    "mod macro_path_mod;\n",
                    "pub fn f() {\n",
                    "    invoke!(crate::foo::helper);\n",
                    "    invoke!(\"crate::foo::helper\");\n",
                    "    invoke!(mod foo);\n",
                    "}\n",
                ),
            ),
        ]);
        let plan = plan_move(&ws, "src/foo.rs", "src/bar.rs", true).unwrap();
        let reviews: Vec<(&str, &str)> = plan
            .review
            .iter()
            .map(|r| (r.file.as_str(), r.reason.as_str()))
            .collect();
        assert!(
            reviews
                .iter()
                .any(|(f, r)| *f == "src/other.rs" && r.contains("include! names")),
            "{reviews:?}"
        );
        assert!(
            reviews
                .iter()
                .any(|(f, r)| *f == "src/other.rs" && r.contains("macro-constructed include!")),
            "{reviews:?}"
        );
        assert!(
            reviews
                .iter()
                .any(|(f, r)| *f == "src/other.rs" && r.contains("cfg_attr")),
            "{reviews:?}"
        );
        assert!(
            reviews
                .iter()
                .any(|(f, r)| *f == "src/other.rs" && r.contains("macro-constructed #[path]")),
            "{reviews:?}"
        );
        assert!(
            plan.review
                .iter()
                .filter(|r| r.file == "src/other.rs" && r.specifier == "invoke!")
                .count()
                == 3,
            "all three macro module mentions (::, string path, mod foo) must be flagged: {:?}",
            plan.review
        );
        apply_move(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(),
            concat!(
                "pub mod bar;\n",
                "pub mod sibling;\n",
                "pub mod other;\n",
                "pub use bar as api;\n",
                "use self::bar;\n",
                "use crate::bar::{self, helper};\n",
                "pub fn top() -> u32 { bar::helper() + helper() }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/sibling.rs")).unwrap(),
            "use super::bar;\npub fn call() -> u32 { bar::helper() + super::bar::helper() }\n"
        );

        // 2. `src/foo/mod.rs` <-> `src/foo.rs` bidirectional toggle keeps module path & child mods
        //    while flagging moved-file `include_str!` and `#[path]` for manual review.
        let (dir2, ws2) = workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"toggle\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod foo;\nuse crate::foo::{self, helper};\nuse self::foo::child;\npub fn top() -> u32 { foo::helper() + helper() + child::val() }\n",
            ),
            (
                "src/foo/mod.rs",
                concat!(
                    "pub mod child;\n",
                    "#[path = \"extra.rs\"]\n",
                    "mod extra;\n",
                    "pub const DATA: &str = include_str!(\"data.txt\");\n",
                    "pub fn helper() -> u32 { 1 }\n",
                ),
            ),
            ("src/foo/child.rs", "pub fn val() -> u32 { 2 }\n"),
            ("src/foo/extra.rs", "pub fn e() {}\n"),
            ("src/foo/data.txt", "hello"),
        ]);
        let to_file = plan_move(&ws2, "src/foo/mod.rs", "src/foo.rs", true).unwrap();
        assert_eq!(to_file.total_edits(), 0);
        assert!(
            to_file
                .review
                .iter()
                .any(|r| r.file == "src/foo.rs" && r.specifier == "data.txt"),
            "{:?}",
            to_file.review
        );
        assert!(
            to_file
                .review
                .iter()
                .any(|r| r.file == "src/foo.rs" && r.specifier == "extra.rs"),
            "{:?}",
            to_file.review
        );
        apply_move(&ws2, &to_file).unwrap();
        assert!(dir2.path().join("src/foo.rs").is_file());
        assert!(!dir2.path().join("src/foo/mod.rs").exists());

        // Reverse toggle `src/foo.rs` -> `src/foo/mod.rs` also succeeds cleanly.
        let to_mod = plan_move(&ws2, "src/foo.rs", "src/foo/mod.rs", true).unwrap();
        assert_eq!(to_mod.total_edits(), 0);
        assert!(
            to_mod
                .review
                .iter()
                .any(|r| r.file == "src/foo/mod.rs" && r.specifier == "data.txt"),
            "{:?}",
            to_mod.review
        );
        apply_move(&ws2, &to_mod).unwrap();
        assert!(dir2.path().join("src/foo/mod.rs").is_file());

        // Moving `mod.rs` to a different module name/dir is still refused.
        let bad = plan_move(&ws2, "src/foo/mod.rs", "src/other/mod.rs", true)
            .unwrap_err()
            .to_string();
        assert!(bad.contains("changes the module tree"), "{bad}");

        // Edition 2015 with child modules refuses `foo/mod.rs` -> `foo.rs`.
        fs::write(
            dir2.path().join("Cargo.toml"),
            "[package]\nname = \"toggle\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
        )
        .unwrap();
        let ed15 = plan_move(&ws2, "src/foo/mod.rs", "src/foo.rs", true)
            .unwrap_err()
            .to_string();
        assert!(ed15.contains("edition 2015"), "{ed15}");

        // 3. Multiple `#[cfg(...)] #[path = "..."]` declarations all rewrite on cross-dir move.
        let (dir3, ws3) = workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"multi\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "#[cfg(unix)]\n",
                    "#[path = \"foo.rs\"]\n",
                    "mod engine;\n",
                    "#[cfg(not(unix))]\n",
                    "#[path = \"foo.rs\"]\n",
                    "mod engine;\n",
                ),
            ),
            ("src/foo.rs", "pub fn run() {}\n"),
        ]);
        let mp = plan_move(&ws3, "src/foo.rs", "src/sub/bar.rs", true).unwrap();
        assert_eq!(mp.total_edits(), 2);
        apply_move(&ws3, &mp).unwrap();
        assert_eq!(
            fs::read_to_string(dir3.path().join("src/lib.rs")).unwrap(),
            concat!(
                "#[cfg(unix)]\n",
                "#[path = \"sub/bar.rs\"]\n",
                "mod engine;\n",
                "#[cfg(not(unix))]\n",
                "#[path = \"sub/bar.rs\"]\n",
                "mod engine;\n",
            )
        );
    }

    #[test]
    fn typescript_esm_reexports_types_js_ext_barrel_and_template_literal_review() {
        let (dir, ws) = workspace(&[
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"paths": {"@/*": ["./src/*"], "@broken/*": ["./missing/*"]}}}"#,
            ),
            (
                "src/old.tsx",
                "export interface Props { label: string }\nexport const Button = (p: Props) => p.label;\n",
            ),
            (
                "src/barrel.ts",
                concat!(
                    "export { Button } from './old';\n",
                    "export * from './old.js';\n",
                    "export * as OldNs from './old.jsx';\n",
                    "import type { Props } from './old.js';\n",
                    "export type T = typeof import('./old.js');\n",
                    "export type U = import('./old').Props;\n",
                    "export const dyn = (n: string) => [import('./old.js'), require('./old')];\n",
                    "export const tplSame = (n: string) => import(`./${n}`);\n",
                    "export const tplMatch = (d: string) => import(`./${d}/old.js`);\n",
                    "export const tplAlias = (d: string) => import(`@/${d}/old`);\n",
                    "export const tplUnrelatedDir = (n: string) => import(`./other/${n}`);\n",
                    "export const tplUnrelatedExt = (n: string) => import(`./${n}.css`);\n",
                    "export { Button as Unresolvable } from '@broken/old';\n",
                    "jest.mock('@/old');\n",
                ),
            ),
            ("src/dir/index.ts", "export const item = 1;\n"),
            (
                "src/dir_user.ts",
                concat!(
                    "import { item as a } from './dir';\n",
                    "import { item as b } from './dir/';\n",
                    "import { item as c } from './dir/index';\n",
                    "import { item as d } from './dir/index.js';\n",
                    "import { item as e } from './dir/index.ts';\n",
                ),
            ),
        ]);

        // 1. Move `src/old.tsx` -> `src/ui/new.tsx`: verify every ESM/type/CJS/ext form rewrites,
        //    preserving `.js` and `.jsx` substitution styles, and listing unresolvable aliases &
        //    matching dynamic template imports (without false positives on `.css` or `./other/`).
        let plan = plan_move(&ws, "src/old.tsx", "src/ui/new.tsx", true).unwrap();
        let review_specs: Vec<&str> = plan.review.iter().map(|r| r.specifier.as_str()).collect();
        assert!(review_specs.contains(&"`./${n}`"), "{review_specs:?}");
        assert!(
            review_specs.contains(&"`./${d}/old.js`"),
            "{review_specs:?}"
        );
        assert!(review_specs.contains(&"`@/${d}/old`"), "{review_specs:?}");
        assert!(review_specs.contains(&"@/old"), "{review_specs:?}");
        assert!(
            !review_specs.contains(&"`./other/${n}`"),
            "unrelated dir template must not be flagged: {review_specs:?}"
        );
        assert!(
            !review_specs.contains(&"`./${n}.css`"),
            "unrelated ext template must not be flagged: {review_specs:?}"
        );
        apply_move(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/barrel.ts")).unwrap(),
            concat!(
                "export { Button } from './ui/new';\n",
                "export * from './ui/new.js';\n",
                "export * as OldNs from './ui/new.jsx';\n",
                "import type { Props } from './ui/new.js';\n",
                "export type T = typeof import('./ui/new.js');\n",
                "export type U = import('./ui/new').Props;\n",
                "export const dyn = (n: string) => [import('./ui/new.js'), require('./ui/new')];\n",
                "export const tplSame = (n: string) => import(`./${n}`);\n",
                "export const tplMatch = (d: string) => import(`./${d}/old.js`);\n",
                "export const tplAlias = (d: string) => import(`@/${d}/old`);\n",
                "export const tplUnrelatedDir = (n: string) => import(`./other/${n}`);\n",
                "export const tplUnrelatedExt = (n: string) => import(`./${n}.css`);\n",
                "export { Button as Unresolvable } from '@broken/old';\n",
                "jest.mock('@/old');\n",
            )
        );

        // 2. Barrel `src/dir/index.ts` <-> `src/dir.ts` round-trip.
        let flatten = plan_move(&ws, "src/dir/index.ts", "src/dir.ts", true).unwrap();
        apply_move(&ws, &flatten).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/dir_user.ts")).unwrap(),
            concat!(
                "import { item as a } from './dir';\n",
                "import { item as b } from './dir';\n",
                "import { item as c } from './dir';\n",
                "import { item as d } from './dir.js';\n",
                "import { item as e } from './dir.ts';\n",
            )
        );
        let unflatten = plan_move(&ws, "src/dir.ts", "src/dir/index.ts", true).unwrap();
        apply_move(&ws, &unflatten).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/dir_user.ts")).unwrap(),
            concat!(
                "import { item as a } from './dir';\n",
                "import { item as b } from './dir';\n",
                "import { item as c } from './dir';\n",
                "import { item as d } from './dir/index.js';\n",
                "import { item as e } from './dir/index.ts';\n",
            )
        );

        // 3. Unresolvable `@/...` alias (tsconfig points `@/*` to `./dist/*` instead of `./src/*`)
        //    must be listed under `needs_manual_review` and never dropped or corrupted.
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{"compilerOptions": {"paths": {"@/*": ["./dist/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/dist_user.ts"),
            "import { Button } from '@/ui/new';\nexport const b = Button;\n",
        )
        .unwrap();
        let unres = plan_move(&ws, "src/ui/new.tsx", "src/ui/button.tsx", true).unwrap();
        assert!(edits_of(&unres, "src/dist_user.ts").is_empty());
        assert!(
            unres
                .review
                .iter()
                .any(|r| r.file == "src/dist_user.ts" && r.specifier == "@/ui/new"),
            "{:?}",
            unres.review
        );
    }

    #[test]
    fn python_move_init_reexports_and_workspace_root_escape_guards() {
        let (dir, ws) = workspace(&[
            (
                "pkg/__init__.py",
                concat!(
                    "from .a import Foo\n",
                    "from . import a\n",
                    "from .a import *\n",
                    "__all__ = [\"Foo\", \"a\"]\n",
                ),
            ),
            ("pkg/a.py", "class Foo:\n    pass\n"),
            ("pkg/sub/__init__.py", ""),
            (
                "pkg/sub/caller.py",
                "from ..a import Foo\nfrom .. import a as mod_a\n",
            ),
            (
                "app.py",
                "from pkg.a import Foo\nimport pkg.a as alias\nx = (Foo, alias.Foo)\n",
            ),
            // `src/` layout without `src/__init__.py` (non-package source root).
            ("src/alpha/__init__.py", ""),
            ("src/alpha/helper.py", "H = 1\n"),
            ("src/alpha/sub/__init__.py", ""),
            ("src/alpha/sub/mod.py", "from ..helper import H\nVAL = H\n"),
            ("src/beta/__init__.py", ""),
        ]);

        // 1. Move `pkg/a.py` -> `pkg/sub/b.py`: updates `__init__.py` re-exports, `from ..a`,
        //    `from pkg.a`, and `import pkg.a as alias`.
        let plan = plan_move(&ws, "pkg/a.py", "pkg/sub/b.py", true).unwrap();
        assert!(plan.review.is_empty(), "{:?}", plan.review);
        apply_move(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("pkg/__init__.py")).unwrap(),
            concat!(
                "from .sub.b import Foo\n",
                "from .sub import b as a\n",
                "from .sub.b import *\n",
                "__all__ = [\"Foo\", \"a\"]\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("pkg/sub/caller.py")).unwrap(),
            "from .b import Foo\nfrom . import b as mod_a\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("app.py")).unwrap(),
            "from pkg.sub.b import Foo\nimport pkg.sub.b as alias\nx = (Foo, alias.Foo)\n"
        );

        // 2. Guard non-package `src/` root escape: moving `src/alpha/sub/mod.py` (with `..helper`)
        //    to `src/beta/mod.py` must NOT rewrite to illegal `..alpha.helper` (same dot count!).
        let src_escape = plan_move(&ws, "src/alpha/sub/mod.py", "src/beta/mod.py", true).unwrap();
        assert!(
            edits_of(&src_escape, "src/beta/mod.py").is_empty(),
            "must not climb through non-package src/: {:?}",
            edits_of(&src_escape, "src/beta/mod.py")
        );
        assert!(
            src_escape
                .review
                .iter()
                .any(|r| r.file == "src/beta/mod.py" && r.specifier == "..helper"),
            "{:?}",
            src_escape.review
        );

        // 3. Moving `pkg/sub/b.py` to workspace root `top_b.py` guards relative imports cleanly.
        let root_escape = plan_move(&ws, "pkg/sub/b.py", "top_b.py", true).unwrap();
        assert!(
            root_escape
                .review
                .iter()
                .any(|r| r.file == "pkg/__init__.py" && r.reason.contains("the workspace root")),
            "{:?}",
            root_escape.review
        );
    }

    #[test]
    fn go_move_same_package_rename_and_cross_package_manual_review() {
        let (dir, ws) = workspace(&[
            ("go.mod", "module example.com/app\n\ngo 1.22\n"),
            (
                "util/a.go",
                "package util\n\nfunc init() {}\n\nfunc Helper() int { return shared() }\n",
            ),
            (
                "util/b.go",
                "package util\n\nfunc shared() int { return 1 }\n",
            ),
            ("other/x.go", "package other\n\nfunc X() int { return 2 }\n"),
            (
                "cmd/main.go",
                concat!(
                    "package main\n\n",
                    "import \"example.com/app/util\"\n\n",
                    "func main() { _ = util.Helper() }\n",
                ),
            ),
            (
                "cmd/side.go",
                "package main\n\nimport _ \"example.com/app/util\"\n",
            ),
        ]);

        // 1. Same-package rename: clean, 0 edits, 0 reviews.
        let same = plan_move(&ws, "util/a.go", "util/renamed.go", true).unwrap();
        assert_eq!(same.total_edits(), 0);
        assert!(same.review.is_empty(), "{:?}", same.review);
        assert!(same.notes.iter().any(|n| n.contains("same directory")));

        // 2. Cross-package split into empty dir `fresh/a.go`: reports callers, blank init() import,
        //    sibling ref, and mismatched package clause under `needs_manual_review`.
        let split = plan_move(&ws, "util/a.go", "fresh/a.go", true).unwrap();
        assert_eq!(split.total_edits(), 0);
        assert!(
            split
                .review
                .iter()
                .any(|r| r.file == "cmd/main.go" && r.reason.contains("uses Helper")),
            "{:?}",
            split.review
        );
        assert!(
            split
                .review
                .iter()
                .any(|r| r.file == "cmd/side.go" && r.reason.contains("init()")),
            "{:?}",
            split.review
        );
        assert!(
            split
                .review
                .iter()
                .any(|r| r.file == "fresh/a.go" && r.specifier == "package util"),
            "{:?}",
            split.review
        );

        // 3. Moving into a directory with a different resident package flags package mismatch.
        let into_other = plan_move(&ws, "util/a.go", "other/a.go", true).unwrap();
        assert_eq!(into_other.total_edits(), 0);
        assert!(
            into_other.review.iter().any(|r| r.file == "other/a.go"
                && r.specifier == "package util"
                && r.reason.contains("package other")),
            "{:?}",
            into_other.review
        );

        // 4. Without `go.mod`, cross-package move into different resident package STILL reports review.
        fs::remove_file(dir.path().join("go.mod")).unwrap();
        let no_mod = plan_move(&ws, "util/a.go", "other/a.go", true).unwrap();
        assert!(
            no_mod.review.iter().any(|r| r.file == "other/a.go"
                && r.specifier == "package util"
                && r.reason.contains("package other")),
            "{:?}",
            no_mod.review
        );
    }

    #[test]
    fn c_cpp_header_move_rewrites_relative_includes_preserves_system_and_rolls_back() {
        let (dir, ws) = workspace(&[
            (
                "include/types.hpp",
                "#pragma once\nstruct OrderId { int id; };\n",
            ),
            (
                "include/order.hpp",
                concat!(
                    "#pragma once\n",
                    "#include <string>\n",
                    "#include \"types.hpp\"\n",
                    "struct Order { OrderId id; std::string name; };\n",
                ),
            ),
            (
                "include/api.hpp",
                concat!(
                    "#pragma once\n",
                    "#include \"order.hpp\"\n",
                    "#include \"./order.hpp\"\n",
                    "// #include \"order.hpp\"\n",
                    "inline const char* note() { return \"#include \\\"order.hpp\\\"\"; }\n",
                ),
            ),
            (
                "src/app.cpp",
                concat!(
                    "#include <vector>\n",
                    "#include <order.hpp>\n",
                    "#include \"order.hpp\"\n",
                    "#include \"../include/order.hpp\"\n",
                    "int main() { return 0; }\n",
                ),
            ),
            ("include/util.hh", "#pragma once\nint util_val();\n"),
            (
                "src/u.cc",
                "#include \"../include/util.hh\"\nint f() { return util_val(); }\n",
            ),
            ("src/table.inc", "int x = 1;\n"),
            (
                "src/consumer.c",
                "#include \"table.inc\"\nint f(void) { return x; }\n",
            ),
            (
                "src/xmacro.c",
                "#define X(v) v\nint val =\n#include \"table.inc\"\n;\n",
            ),
        ]);

        // 1. Move `include/order.hpp` -> `include/billing/order.hpp`:
        //    - rewrites resolved relative includes in `api.hpp`, `app.cpp`, and moved `order.hpp`
        //    - preserves `<vector>`, `<string>`, comments, and string literals
        //    - flags `-I` quoted `"order.hpp"` and `<order.hpp>` in `src/app.cpp` under `needs_manual_review`
        let plan = plan_move(&ws, "include/order.hpp", "include/billing/order.hpp", true).unwrap();
        assert!(plan.rewriting);
        let json = plan_json(&plan, None);
        assert_eq!(json["import_rewriting"], true);
        assert_eq!(json["dry_run"], true);
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/app.cpp" && r.specifier == "<order.hpp>"),
            "angle-bracket match must be listed for review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(|r| r.file == "src/app.cpp"
                && r.specifier == "order.hpp"
                && r.reason.contains("-I")),
            "unresolvable -I quoted include must be listed for review: {:?}",
            plan.review
        );
        assert!(
            !plan
                .review
                .iter()
                .any(|r| r.specifier.contains("vector") || r.specifier.contains("string")),
            "unrelated system headers must not appear in review: {:?}",
            plan.review
        );

        // 2. Stale digest check before apply: modifying `include/api.hpp` aborts with 0 files changed.
        let api_path = dir.path().join("include/api.hpp");
        let api_orig = fs::read_to_string(&api_path).unwrap();
        fs::write(&api_path, format!("{api_orig}// concurrent edit\n")).unwrap();
        let before_abort = snapshot(dir.path());
        let stale_err = apply_move(&ws, &plan).unwrap_err().to_string();
        assert!(stale_err.contains("stale plan"), "{stale_err}");
        assert_eq!(snapshot(dir.path()), before_abort);
        fs::write(&api_path, &api_orig).unwrap();

        // 3. Syntax-gate rejection aborts cleanly with 0 files changed.
        let mut bad_plan = plan.clone();
        let app_entry = bad_plan
            .files
            .iter_mut()
            .find(|f| f.path == "src/app.cpp")
            .unwrap();
        app_entry.edits[0].new = "broken\"\nint ((( = ; \"".to_owned();
        let before_gate = snapshot(dir.path());
        let gate_err = apply_move(&ws, &bad_plan).unwrap_err().to_string();
        assert!(gate_err.contains("unparseable"), "{gate_err}");
        assert_eq!(snapshot(dir.path()), before_gate);

        // 4. Clean apply succeeds atomically.
        let revisions = apply_move(&ws, &plan).unwrap();
        assert_eq!(revisions.len(), 3);
        assert!(!dir.path().join("include/order.hpp").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("include/billing/order.hpp")).unwrap(),
            concat!(
                "#pragma once\n",
                "#include <string>\n",
                "#include \"../types.hpp\"\n",
                "struct Order { OrderId id; std::string name; };\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("include/api.hpp")).unwrap(),
            concat!(
                "#pragma once\n",
                "#include \"billing/order.hpp\"\n",
                "#include \"./billing/order.hpp\"\n",
                "// #include \"order.hpp\"\n",
                "inline const char* note() { return \"#include \\\"order.hpp\\\"\"; }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/app.cpp")).unwrap(),
            concat!(
                "#include <vector>\n",
                "#include <order.hpp>\n",
                "#include \"order.hpp\"\n",
                "#include \"../include/billing/order.hpp\"\n",
                "int main() { return 0; }\n",
            )
        );

        // 5. `.hh` and `.inc` moves rewrite their relative includes cleanly.
        let hh_plan = plan_move(&ws, "include/util.hh", "include/core/util.hh", true).unwrap();
        apply_move(&ws, &hh_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/u.cc")).unwrap(),
            "#include \"../include/core/util.hh\"\nint f() { return util_val(); }\n"
        );

        let inc_plan = plan_move(&ws, "src/table.inc", "src/gen/table.inc", true).unwrap();
        assert!(
            inc_plan
                .review
                .iter()
                .any(|r| r.file == "src/xmacro.c" && r.reason.contains("unparseable")),
            "X-macro #include inside ERROR node must be flagged under needs_manual_review: {:?}",
            inc_plan.review
        );
        apply_move(&ws, &inc_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/consumer.c")).unwrap(),
            "#include \"gen/table.inc\"\nint f(void) { return x; }\n"
        );
        // Unparseable X-macro file stays untouched rather than risking corruption.
        assert_eq!(
            fs::read_to_string(dir.path().join("src/xmacro.c")).unwrap(),
            "#define X(v) v\nint val =\n#include \"table.inc\"\n;\n"
        );
    }

    #[test]
    fn zig_move_rewrites_relative_imports_ignores_std_and_flags_dynamic_and_build() {
        let (dir, ws) = workspace(&[
            ("src/helper.zig", "pub fn one() i32 { return 1; }\n"),
            (
                "src/math.zig",
                concat!(
                    "const std = @import(\"std\");\n",
                    "const helper = @import(\"./helper.zig\");\n",
                    "pub fn add(a: i32) i32 { return a + helper.one(); }\n",
                ),
            ),
            (
                "src/main.zig",
                concat!(
                    "const std = @import(\"std\");\n",
                    "const builtin = @import(\"builtin\");\n",
                    "const httpz = @import(\"httpz\");\n",
                    "const m1 = @import(\"./math.zig\");\n",
                    "const m2 = @import(\"math.zig\");\n",
                    "const pkg = @import(\"math\");\n",
                    "const dyn = @import(dyn_path);\n",
                    "// @import(\"./math.zig\")\n",
                    "const s = \"@import(\\\"./math.zig\\\")\";\n",
                ),
            ),
            (
                "src/sub/worker.zig",
                concat!(
                    "const math = @import(\"../math.zig\");\n",
                    "const nonrel = @import(\"src/math.zig\");\n",
                    "pub fn run() i32 { return math.add(1); }\n",
                ),
            ),
            (
                "build.zig",
                concat!(
                    "const std = @import(\"std\");\n",
                    "pub fn build(b: *std.Build) void {\n",
                    "    _ = b.path(\"src/math.zig\");\n",
                    "}\n",
                ),
            ),
        ]);

        let plan = plan_move(&ws, "src/math.zig", "src/core/math.zig", true).unwrap();
        assert!(plan.rewriting);
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/main.zig" && r.specifier == "math"),
            "non-relative package import matching stem should be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/main.zig" && r.specifier.contains("@import(dyn_path)")),
            "dynamic @import should be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/sub/worker.zig" && r.specifier == "src/math.zig"),
            "non-relative path import should be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "build.zig" && r.specifier == "src/math.zig"),
            "build.zig path mention should be flagged: {:?}",
            plan.review
        );
        assert!(
            !plan
                .review
                .iter()
                .any(|r| matches!(r.specifier.as_str(), "std" | "builtin" | "httpz")),
            "std/builtin/unrelated package must never be flagged: {:?}",
            plan.review
        );

        apply_move(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/core/math.zig")).unwrap(),
            concat!(
                "const std = @import(\"std\");\n",
                "const helper = @import(\"../helper.zig\");\n",
                "pub fn add(a: i32) i32 { return a + helper.one(); }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/main.zig")).unwrap(),
            concat!(
                "const std = @import(\"std\");\n",
                "const builtin = @import(\"builtin\");\n",
                "const httpz = @import(\"httpz\");\n",
                "const m1 = @import(\"./core/math.zig\");\n",
                "const m2 = @import(\"core/math.zig\");\n",
                "const pkg = @import(\"math\");\n",
                "const dyn = @import(dyn_path);\n",
                "// @import(\"./math.zig\")\n",
                "const s = \"@import(\\\"./math.zig\\\")\";\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/sub/worker.zig")).unwrap(),
            concat!(
                "const math = @import(\"../core/math.zig\");\n",
                "const nonrel = @import(\"src/math.zig\");\n",
                "pub fn run() i32 { return math.add(1); }\n",
            )
        );
    }

    #[test]
    fn rust_workspace_cross_crate_move_rewrites_dependents_aliases_and_flags_reexports() {
        let (dir, ws) = workspace(&[
            (
                "Cargo.toml",
                concat!(
                    "[workspace]\n",
                    "members = [\"crates/*\"]\n",
                    "[workspace.dependencies]\n",
                    "foo-ws = { package = \"foo\", path = \"crates/foo\" }\n",
                ),
            ),
            (
                "crates/foo/Cargo.toml",
                "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/foo/src/lib.rs",
                "pub mod bar;\nmod internal;\nmod priv_mod;\npub fn priv_mod() -> i32 { 9 }\npub use internal::secret;\n",
            ),
            ("crates/foo/src/bar.rs", "pub fn calc() -> i32 { 42 }\n"),
            (
                "crates/foo/src/priv_mod.rs",
                "pub fn inner() -> i32 { 1 }\n",
            ),
            ("crates/foo/src/internal.rs", "pub mod secret;\n"),
            (
                "crates/foo/src/internal/secret.rs",
                "pub fn hidden() -> i32 { 7 }\n",
            ),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfoo = { path = \"../foo\" }\n",
            ),
            (
                "crates/app/src/main.rs",
                concat!(
                    "extern crate foo as ext_foo;\n",
                    "use foo::bar;\n",
                    "use foo::bar::*;\n",
                    "use foo::priv_mod;\n",
                    "fn main() { let _ = foo::bar::calc() + bar::calc() + calc() + ext_foo::bar::calc() + priv_mod(); }\n",
                ),
            ),
            (
                "crates/aliased/Cargo.toml",
                "[package]\nname = \"aliased\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmy_foo = { package = \"foo\", path = \"../foo\" }\n",
            ),
            (
                "crates/aliased/src/lib.rs",
                "use my_foo::bar::calc;\npub fn f() -> i32 { calc() + my_foo::bar::calc() }\n",
            ),
            (
                "crates/ws_dep/Cargo.toml",
                "[package]\nname = \"ws_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfoo-ws = { workspace = true }\n",
            ),
            (
                "crates/ws_dep/src/lib.rs",
                "use foo_ws::bar::calc;\npub fn f() -> i32 { calc() }\n",
            ),
            (
                "crates/unrelated/Cargo.toml",
                "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfoo = \"1.0\"\n",
            ),
            (
                "crates/unrelated/src/lib.rs",
                "use foo::bar::ext_fn;\npub fn keep() -> i32 { ext_fn() }\n",
            ),
            (
                "crates/reexport_user/Cargo.toml",
                "[package]\nname = \"reexport_user\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfoo = { path = \"../foo\" }\n",
            ),
            (
                "crates/reexport_user/src/lib.rs",
                "use foo::secret::hidden;\npub fn f() -> i32 { hidden() }\n",
            ),
        ]);

        // 1. Move public module `crates/foo/src/bar.rs` -> `crates/foo/src/baz.rs`.
        let plan = plan_move(&ws, "crates/foo/src/bar.rs", "crates/foo/src/baz.rs", true).unwrap();
        apply_move(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(dir.path().join("crates/foo/src/lib.rs")).unwrap(),
            "pub mod baz;\nmod internal;\nmod priv_mod;\npub fn priv_mod() -> i32 { 9 }\npub use internal::secret;\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("crates/app/src/main.rs")).unwrap(),
            concat!(
                "extern crate foo as ext_foo;\n",
                "use foo::baz;\n",
                "use foo::baz::*;\n",
                "use foo::priv_mod;\n",
                "fn main() { let _ = foo::baz::calc() + baz::calc() + calc() + ext_foo::baz::calc() + priv_mod(); }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("crates/aliased/src/lib.rs")).unwrap(),
            "use my_foo::baz::calc;\npub fn f() -> i32 { calc() + my_foo::baz::calc() }\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("crates/ws_dep/src/lib.rs")).unwrap(),
            "use foo_ws::baz::calc;\npub fn f() -> i32 { calc() }\n"
        );
        // Unrelated sibling crate depending on external `foo = "1.0"` stays untouched!
        assert_eq!(
            fs::read_to_string(dir.path().join("crates/unrelated/src/lib.rs")).unwrap(),
            "use foo::bar::ext_fn;\npub fn keep() -> i32 { ext_fn() }\n"
        );

        // 2. Move re-exported module `crates/foo/src/internal/secret.rs` -> `crates/foo/src/internal/vault.rs`.
        //    Sibling crate referencing `foo::secret::hidden` via the re-export MUST be listed under
        //    `needs_manual_review` (never silently broken!).
        let reexport_plan = plan_move(
            &ws,
            "crates/foo/src/internal/secret.rs",
            "crates/foo/src/internal/vault.rs",
            true,
        )
        .unwrap();
        assert!(
            reexport_plan
                .review
                .iter()
                .any(|r| r.file == "crates/reexport_user/src/lib.rs"
                    && r.reason.contains("re-export")),
            "cross-crate user of re-exported module must be flagged for manual review: {:?}",
            reexport_plan.review
        );
        apply_move(&ws, &reexport_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("crates/foo/src/lib.rs")).unwrap(),
            "pub mod baz;\nmod internal;\nmod priv_mod;\npub fn priv_mod() -> i32 { 9 }\npub use internal::vault;\n"
        );

        // 3. Moving a PRIVATE module `crates/foo/src/priv_mod.rs` -> `crates/foo/src/priv_v2.rs`
        //    must NOT falsely rewrite `crates/app`'s `use foo::priv_mod;` (which imports `pub fn priv_mod`).
        let priv_plan = plan_move(
            &ws,
            "crates/foo/src/priv_mod.rs",
            "crates/foo/src/priv_v2.rs",
            true,
        )
        .unwrap();
        assert!(
            edits_of(&priv_plan, "crates/app/src/main.rs").is_empty(),
            "private module move must not touch sibling crate's public fn import: {:?}",
            edits_of(&priv_plan, "crates/app/src/main.rs")
        );
        apply_move(&ws, &priv_plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("crates/app/src/main.rs"))
                .unwrap()
                .contains("use foo::priv_mod;")
        );
    }

    #[test]
    fn java_move_rewrites_package_exact_and_static_imports_and_flags_wildcard_same_pkg_and_reflection()
     {
        let (dir, ws) = workspace(&[
            (
                "src/main/java/com/acme/billing/Tax.java",
                concat!(
                    "package com.acme.billing;\n",
                    "\n",
                    "public class Tax {\n",
                    "    public static final int RATE = 5;\n",
                    "    public static class Bracket {}\n",
                    "    public static int withFee() { return Fee.BASE + RATE; }\n",
                    "}\n",
                ),
            ),
            (
                "src/main/java/com/acme/billing/Fee.java",
                concat!(
                    "package com.acme.billing;\n",
                    "\n",
                    "public class Fee {\n",
                    "    public static final int BASE = 2;\n",
                    "    public int compute() { return Tax.RATE; }\n",
                    "}\n",
                ),
            ),
            (
                "src/main/java/com/acme/app/App.java",
                concat!(
                    "package com.acme.app;\n",
                    "\n",
                    "// import com.acme.billing.Tax;\n",
                    "import com.acme.billing.Tax;\n",
                    "import com.acme.billing.Tax.Bracket;\n",
                    "import static com.acme.billing.Tax.RATE;\n",
                    "import static com.acme.billing.Tax.*;\n",
                    "\n",
                    "public class App {\n",
                    "    String note = \"com.acme.billing.Tax\";\n",
                    "    int run() { return RATE + Tax.withFee(); }\n",
                    "}\n",
                ),
            ),
            (
                "src/test/java/com/acme/app/WildcardTest.java",
                concat!(
                    "package com.acme.app;\n",
                    "import com.acme.billing.*;\n",
                    "public class WildcardTest {\n",
                    "    Tax t;\n",
                    "}\n",
                ),
            ),
            (
                "src/main/java/com/acme/app/ReflectLoader.java",
                concat!(
                    "package com.acme.app;\n",
                    "public class ReflectLoader {\n",
                    "    Class<?> load(String pkg) throws Exception {\n",
                    "        Class<?> a = Class.forName(\"com.acme.billing.Tax\");\n",
                    "        Class<?> b = Class.forName(\"com.acme.billing.Tax$Bracket\");\n",
                    "        Class<?> c = Class.forName(pkg + \".Tax\");\n",
                    "        com.acme.billing.Tax inline = null;\n",
                    "        return a;\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ]);

        // 1. Planning (dry-run) never mutates disk.
        let before = snapshot(dir.path());
        let plan = plan_move(
            &ws,
            "src/main/java/com/acme/billing/Tax.java",
            "src/main/java/com/acme/pricing/Tax.java",
            true,
        )
        .unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "Java");

        // Manual review flags wildcard import, same-package refs (both directions),
        // Class.forName literals/dynamic, and inline FQN.
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/test/java/com/acme/app/WildcardTest.java"
                    && r.specifier == "com.acme.billing.*"),
            "wildcard import must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/billing/Fee.java" && r.specifier == "Tax"
            ),
            "inbound same-package implicit ref must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/pricing/Tax.java" && r.specifier == "Fee"
            ),
            "outbound same-package implicit ref must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/app/ReflectLoader.java"
                    && r.specifier == "com.acme.billing.Tax"
                    && r.reason.contains("Class.forName")
            ),
            "Class.forName literal must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/app/ReflectLoader.java"
                    && r.specifier == "com.acme.billing.Tax$Bracket"
            ),
            "Class.forName inner class must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/app/ReflectLoader.java"
                    && r.reason.contains("dynamic Class.forName")
            ),
            "dynamic Class.forName must be in manual review: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(
                |r| r.file == "src/main/java/com/acme/app/ReflectLoader.java"
                    && r.reason.contains("fully-qualified")
            ),
            "inline FQN must be in manual review: {:?}",
            plan.review
        );

        // 2. Syntax-gate rollback: a malformed edit aborts with 0 files changed.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "com..broken;;;{".to_owned();
        let gate_err = apply_move(&ws, &broken).unwrap_err().to_string();
        assert!(gate_err.contains("0 files changed"), "{gate_err}");
        assert_eq!(snapshot(dir.path()), before);

        // 3. Apply valid plan and verify exact rewrites, preserved comments/strings.
        apply_move(&ws, &plan).unwrap();
        assert!(
            !dir.path()
                .join("src/main/java/com/acme/billing/Tax.java")
                .exists()
        );
        assert!(
            fs::read_to_string(dir.path().join("src/main/java/com/acme/pricing/Tax.java"))
                .unwrap()
                .starts_with("package com.acme.pricing;\n")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/main/java/com/acme/app/App.java")).unwrap(),
            concat!(
                "package com.acme.app;\n",
                "\n",
                "// import com.acme.billing.Tax;\n",
                "import com.acme.pricing.Tax;\n",
                "import com.acme.pricing.Tax.Bracket;\n",
                "import static com.acme.pricing.Tax.RATE;\n",
                "import static com.acme.pricing.Tax.*;\n",
                "\n",
                "public class App {\n",
                "    String note = \"com.acme.billing.Tax\";\n",
                "    int run() { return RATE + Tax.withFee(); }\n",
                "}\n",
            )
        );
        // Wildcard file was NOT rewritten.
        assert!(
            fs::read_to_string(
                dir.path()
                    .join("src/test/java/com/acme/app/WildcardTest.java")
            )
            .unwrap()
            .contains("import com.acme.billing.*;")
        );

        // 4. Cross-language move (.java -> .kt) is refused.
        assert!(
            plan_move(
                &ws,
                "src/main/java/com/acme/pricing/Tax.java",
                "src/main/kotlin/com/acme/pricing/Tax.kt",
                true
            )
            .is_err()
        );

        // 5. Invalid package directory segment (hyphen) flags manual review without invalid edits.
        let invalid_plan = plan_move(
            &ws,
            "src/main/java/com/acme/pricing/Tax.java",
            "src/main/java/com/bad-pkg/Tax.java",
            true,
        )
        .unwrap();
        assert_eq!(invalid_plan.total_edits(), 0);
        assert!(
            invalid_plan
                .review
                .iter()
                .any(|r| r.reason.contains("invalid identifier")),
            "{:?}",
            invalid_plan.review
        );

        // 6. Bare workspace package root (no `src/` prefix) also derives packages cleanly.
        let (dir2, ws2) = workspace(&[
            (
                "com/demo/oldpkg/Item.java",
                "package com.demo.oldpkg;\npublic class Item {}\n",
            ),
            (
                "com/demo/app/Main.java",
                "package com.demo.app;\nimport com.demo.oldpkg.Item;\npublic class Main { Item x; }\n",
            ),
        ]);
        let bare_plan = plan_move(
            &ws2,
            "com/demo/oldpkg/Item.java",
            "com/demo/newpkg/Item.java",
            true,
        )
        .unwrap();
        apply_move(&ws2, &bare_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir2.path().join("com/demo/newpkg/Item.java")).unwrap(),
            "package com.demo.newpkg;\npublic class Item {}\n"
        );
        assert_eq!(
            fs::read_to_string(dir2.path().join("com/demo/app/Main.java")).unwrap(),
            "package com.demo.app;\nimport com.demo.newpkg.Item;\npublic class Main { Item x; }\n"
        );
    }

    #[test]
    fn kotlin_move_rewrites_package_exact_and_aliased_imports_and_flags_wildcard_and_same_pkg() {
        let (dir, ws) = workspace(&[
            (
                "src/main/kotlin/com/acme/billing/Calc.kt",
                concat!(
                    "package com.acme.billing\n",
                    "\n",
                    "class Calc {\n",
                    "    enum class Mode { FAST }\n",
                    "}\n",
                    "fun computeTax(x: Int): Int = x + Helper.BONUS\n",
                    "val DEFAULT_RATE = 5\n",
                ),
            ),
            (
                "src/main/kotlin/com/acme/billing/Helper.kt",
                concat!(
                    "package com.acme.billing\n",
                    "\n",
                    "object Helper {\n",
                    "    const val BONUS = 1\n",
                    "    fun total(x: Int): Int = computeTax(x)\n",
                    "}\n",
                ),
            ),
            (
                "src/main/kotlin/com/acme/app/Runner.kt",
                concat!(
                    "package com.acme.app\n",
                    "\n",
                    "// import com.acme.billing.Calc\n",
                    "import com.acme.billing.Calc\n",
                    "import com.acme.billing.Calc as TaxCalc\n",
                    "import com.acme.billing.Calc.Mode\n",
                    "import com.acme.billing.computeTax\n",
                    "import com.acme.billing.DEFAULT_RATE\n",
                    "\n",
                    "fun run(): Int = computeTax(DEFAULT_RATE)\n",
                ),
            ),
            (
                "src/test/kotlin/com/acme/app/WildTest.kts",
                concat!(
                    "package com.acme.app\n",
                    "import com.acme.billing.*\n",
                    "val v = computeTax(1)\n",
                ),
            ),
            (
                "src/main/java/com/acme/app/JavaCaller.java",
                concat!(
                    "package com.acme.app;\n",
                    "import com.acme.billing.Calc;\n",
                    "import com.acme.billing.CalcKt;\n",
                    "public class JavaCaller { Calc c; }\n",
                ),
            ),
        ]);

        let before = snapshot(dir.path());
        let plan = plan_move(
            &ws,
            "src/main/kotlin/com/acme/billing/Calc.kt",
            "src/main/kotlin/com/acme/pricing/Calc.kt",
            true,
        )
        .unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "Kotlin");

        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/test/kotlin/com/acme/app/WildTest.kts"
                    && r.specifier == "com.acme.billing.*"),
            "wildcard import must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/main/kotlin/com/acme/billing/Helper.kt"
                    && r.specifier == "computeTax"),
            "inbound same-package call must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/main/kotlin/com/acme/pricing/Calc.kt"
                    && r.specifier == "Helper"),
            "outbound same-package ref must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/main/java/com/acme/app/JavaCaller.java"
                    && r.specifier == "com.acme.billing.CalcKt"),
            "Java CalcKt facade import must be flagged: {:?}",
            plan.review
        );

        // Syntax-gate rollback on broken Kotlin edit.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "com..{broken".to_owned();
        assert!(apply_move(&ws, &broken).is_err());
        assert_eq!(snapshot(dir.path()), before);

        apply_move(&ws, &plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("src/main/kotlin/com/acme/pricing/Calc.kt"))
                .unwrap()
                .starts_with("package com.acme.pricing\n")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/main/kotlin/com/acme/app/Runner.kt")).unwrap(),
            concat!(
                "package com.acme.app\n",
                "\n",
                "// import com.acme.billing.Calc\n",
                "import com.acme.pricing.Calc\n",
                "import com.acme.pricing.Calc as TaxCalc\n",
                "import com.acme.pricing.Calc.Mode\n",
                "import com.acme.pricing.computeTax\n",
                "import com.acme.pricing.DEFAULT_RATE\n",
                "\n",
                "fun run(): Int = computeTax(DEFAULT_RATE)\n",
            )
        );
        assert_eq!(
            fs::read_to_string(
                dir.path()
                    .join("src/main/java/com/acme/app/JavaCaller.java")
            )
            .unwrap(),
            concat!(
                "package com.acme.app;\n",
                "import com.acme.pricing.Calc;\n",
                "import com.acme.billing.CalcKt;\n",
                "public class JavaCaller { Calc c; }\n",
            )
        );
    }

    #[test]
    fn ruby_move_rewrites_inbound_and_outbound_require_relative_and_flags_dynamic_require_and_autoload()
     {
        let (dir, ws) = workspace(&[
            (
                "lib/billing/money.rb",
                "module Money\n  def self.cents(n) = n * 100\nend\n",
            ),
            (
                "lib/shared/round.rb",
                "module Round\n  def self.up(n) = n\nend\n",
            ),
            (
                "lib/billing/tax.rb",
                concat!(
                    "require_relative './money'\n",
                    "require_relative '../shared/round.rb'\n",
                    "# require_relative './money'\n",
                    "module Tax\n",
                    "  def self.calc(n) = Round.up(Money.cents(n))\n",
                    "end\n",
                ),
            ),
            (
                "lib/app.rb",
                concat!(
                    "require_relative 'billing/tax'\n",
                    "Kernel.require_relative('billing/tax.rb')\n",
                    "require 'billing/tax'\n",
                    "autoload :Tax, 'billing/tax'\n",
                ),
            ),
            (
                "lib/billing/runner.rb",
                concat!(
                    "require_relative './tax.rb'\n",
                    "require_relative \"../billing/tax\"\n",
                    "dir = 'billing'\n",
                    "require_relative \"#{dir}/tax\"\n",
                    "require File.expand_path('../billing/tax', __FILE__)\n",
                ),
            ),
        ]);

        let before = snapshot(dir.path());
        let plan = plan_move(&ws, "lib/billing/tax.rb", "lib/pricing/core/tax.rb", true).unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "Ruby");

        assert!(
            plan.review.iter().any(|r| r.file == "lib/app.rb"
                && r.specifier == "billing/tax"
                && r.reason.contains("require")),
            "static require must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(|r| r.file == "lib/app.rb"
                && r.specifier == "billing/tax"
                && r.reason.contains("autoload")),
            "autoload must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "lib/billing/runner.rb" && r.reason.contains("interpolated")),
            "interpolated require_relative must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "lib/billing/runner.rb" && r.reason.contains("dynamic require")),
            "dynamic require must be flagged: {:?}",
            plan.review
        );

        // Syntax-gate rollback on broken Ruby edit.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "bad' (unclosed".to_owned();
        assert!(apply_move(&ws, &broken).is_err());
        assert_eq!(snapshot(dir.path()), before);

        apply_move(&ws, &plan).unwrap();
        assert!(!dir.path().join("lib/billing/tax.rb").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("lib/pricing/core/tax.rb")).unwrap(),
            concat!(
                "require_relative '../../billing/money'\n",
                "require_relative '../../shared/round.rb'\n",
                "# require_relative './money'\n",
                "module Tax\n",
                "  def self.calc(n) = Round.up(Money.cents(n))\n",
                "end\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("lib/app.rb")).unwrap(),
            concat!(
                "require_relative 'pricing/core/tax'\n",
                "Kernel.require_relative('pricing/core/tax.rb')\n",
                "require 'billing/tax'\n",
                "autoload :Tax, 'billing/tax'\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("lib/billing/runner.rb")).unwrap(),
            concat!(
                "require_relative '../pricing/core/tax.rb'\n",
                "require_relative \"../pricing/core/tax\"\n",
                "dir = 'billing'\n",
                "require_relative \"#{dir}/tax\"\n",
                "require File.expand_path('../billing/tax', __FILE__)\n",
            )
        );
    }

    #[test]
    fn php_move_rewrites_inbound_and_outbound_relative_and_dir_concat_includes_and_flags_psr4_and_dynamic()
     {
        let (dir, ws) = workspace(&[
            (
                "src/Billing/Money.php",
                "<?php\nfunction money_cents(int $n): int { return $n * 100; }\n",
            ),
            ("src/Billing/rates.php", "<?php\n$RATE = 5;\n"),
            (
                "src/Billing/Tax.php",
                concat!(
                    "<?php\n",
                    "namespace App\\Billing;\n",
                    "require_once __DIR__ . '/Money.php';\n",
                    "include './rates.php';\n",
                    "class Tax {\n",
                    "    public static function calc(int $n): int { return $n; }\n",
                    "}\n",
                ),
            ),
            (
                "src/index.php",
                concat!(
                    "<?php\n",
                    "// require 'Billing/Tax.php';\n",
                    "require 'Billing/Tax.php';\n",
                    "require_once __DIR__ . '/Billing/Tax.php';\n",
                    "require_once(dirname(__FILE__) . '/Billing/Tax.php');\n",
                    "use App\\Billing\\Tax;\n",
                    "$dyn = 'Billing/Tax.php';\n",
                    "require $dyn;\n",
                ),
            ),
            (
                "src/Billing/Runner.php",
                concat!(
                    "<?php\n",
                    "use App\\Billing\\{Tax as BillingTax, Other};\n",
                    "require_once('./Tax.php');\n",
                    "include_once(__DIR__ . \"/../Billing/Tax.php\");\n",
                    "$sub = 'Billing';\n",
                    "include \"$sub/Tax.php\";\n",
                ),
            ),
        ]);

        let before = snapshot(dir.path());
        let plan = plan_move(&ws, "src/Billing/Tax.php", "src/Pricing/Core/Tax.php", true).unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "PHP");

        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/Pricing/Core/Tax.php"
                    && r.specifier == "App\\Billing"
                    && r.reason.contains("PSR-4 namespace")),
            "PSR-4 namespace must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review.iter().any(|r| r.file == "src/index.php"
                && r.specifier == "App\\Billing\\Tax"
                && r.reason.contains("PSR-4")),
            "PSR-4 use must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/Billing/Runner.php"
                    && r.specifier == "App\\Billing\\Tax"
                    && r.reason.contains("PSR-4")),
            "grouped PSR-4 use must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/index.php" && r.reason.contains("dynamic PHP")),
            "dynamic variable require must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "src/Billing/Runner.php" && r.reason.contains("dynamic PHP")),
            "interpolated include must be flagged: {:?}",
            plan.review
        );

        // Syntax-gate rollback on broken PHP edit.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "bad'; {{{".to_owned();
        assert!(apply_move(&ws, &broken).is_err());
        assert_eq!(snapshot(dir.path()), before);

        apply_move(&ws, &plan).unwrap();
        assert!(!dir.path().join("src/Billing/Tax.php").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("src/Pricing/Core/Tax.php")).unwrap(),
            concat!(
                "<?php\n",
                "namespace App\\Billing;\n",
                "require_once __DIR__ . '/../../Billing/Money.php';\n",
                "include '../../Billing/rates.php';\n",
                "class Tax {\n",
                "    public static function calc(int $n): int { return $n; }\n",
                "}\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/index.php")).unwrap(),
            concat!(
                "<?php\n",
                "// require 'Billing/Tax.php';\n",
                "require 'Pricing/Core/Tax.php';\n",
                "require_once __DIR__ . '/Pricing/Core/Tax.php';\n",
                "require_once(dirname(__FILE__) . '/Pricing/Core/Tax.php');\n",
                "use App\\Billing\\Tax;\n",
                "$dyn = 'Billing/Tax.php';\n",
                "require $dyn;\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/Billing/Runner.php")).unwrap(),
            concat!(
                "<?php\n",
                "use App\\Billing\\{Tax as BillingTax, Other};\n",
                "require_once('../Pricing/Core/Tax.php');\n",
                "include_once(__DIR__ . \"/../Pricing/Core/Tax.php\");\n",
                "$sub = 'Billing';\n",
                "include \"$sub/Tax.php\";\n",
            )
        );
    }

    #[test]
    fn csharp_move_rewrites_file_and_block_namespaces_usings_and_flags_globals_csproj_and_reflection()
     {
        // Part A: File-scoped namespace in a `.csproj` project where `Tax.cs` is the sole file
        // in `Acme.Shop.Billing` (unambiguous `using`, `using static`, `using Alias = ...`),
        // alongside `global using`, `.csproj <Compile Include=...>`, and `Type.GetType(...)`.
        let (dir, ws) = workspace(&[
            (
                "App.csproj",
                concat!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n",
                    "  <PropertyGroup>\n",
                    "    <RootNamespace>Acme.Shop</RootNamespace>\n",
                    "  </PropertyGroup>\n",
                    "  <ItemGroup>\n",
                    "    <!-- <Compile Include=\"Billing\\Tax.cs\" /> -->\n",
                    "    <Compile Include=\"Billing\\Tax.cs\" />\n",
                    "  </ItemGroup>\n",
                    "</Project>\n",
                ),
            ),
            (
                "Billing/Tax.cs",
                concat!(
                    "namespace Acme.Shop.Billing;\n",
                    "\n",
                    "public class Tax\n",
                    "{\n",
                    "    public const int Rate = 5;\n",
                    "    public static int Calc(int n) => n + Rate;\n",
                    "}\n",
                ),
            ),
            ("GlobalUsings.cs", "global using Acme.Shop.Billing;\n"),
            (
                "App/Program.cs",
                concat!(
                    "// using Acme.Shop.Billing;\n",
                    "using Acme.Shop.Billing;\n",
                    "using static Acme.Shop.Billing.Tax;\n",
                    "using TaxAlias = Acme.Shop.Billing.Tax;\n",
                    "using System;\n",
                    "\n",
                    "namespace Acme.Shop.App;\n",
                    "\n",
                    "public class Program\n",
                    "{\n",
                    "    public string Note = \"Acme.Shop.Billing.Tax\";\n",
                    "    public int Run(string name)\n",
                    "    {\n",
                    "        var t = Type.GetType(\"Acme.Shop.Billing.Tax, Acme.Shop\");\n",
                    "        var d = Type.GetType($\"Acme.Shop.Billing.{name}\");\n",
                    "        return Calc(Rate) + (t == d ? 0 : 1);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ]);

        let before = snapshot(dir.path());
        let plan = plan_move(&ws, "Billing/Tax.cs", "Pricing/Tax.cs", true).unwrap();
        // Dry-run / planning never mutates files on disk.
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "C#");

        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "GlobalUsings.cs" && r.reason.contains("global using")),
            "global using must be flagged: {:?}",
            plan.review
        );
        let csproj_flags: Vec<_> = plan
            .review
            .iter()
            .filter(|r| r.file == "App.csproj")
            .collect();
        assert_eq!(
            csproj_flags.len(),
            1,
            "expected exactly 1 uncommented .csproj <Compile> flag: {csproj_flags:?}"
        );
        assert_eq!(csproj_flags[0].line, 7);
        assert_eq!(csproj_flags[0].specifier, "Billing\\Tax.cs");
        assert!(
            plan.review.iter().any(|r| r.file == "App/Program.cs"
                && r.specifier == "Acme.Shop.Billing.Tax, Acme.Shop"
                && r.reason.contains("Type.GetType")),
            "static Type.GetType must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "App/Program.cs" && r.reason.contains("dynamic Type.GetType")),
            "dynamic Type.GetType must be flagged: {:?}",
            plan.review
        );

        // Syntax-gate rollback on broken C# edit.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "Acme..{broken".to_owned();
        let err = apply_move(&ws, &broken).unwrap_err().to_string();
        assert!(err.contains("0 files changed"), "{err}");
        assert_eq!(snapshot(dir.path()), before);

        // Apply valid plan and verify exact rewrites & preserved comments/strings/global using.
        apply_move(&ws, &plan).unwrap();
        assert!(!dir.path().join("Billing/Tax.cs").exists());
        assert!(
            fs::read_to_string(dir.path().join("Pricing/Tax.cs"))
                .unwrap()
                .starts_with("namespace Acme.Shop.Pricing;\n")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("GlobalUsings.cs")).unwrap(),
            "global using Acme.Shop.Billing;\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("App/Program.cs")).unwrap(),
            concat!(
                "// using Acme.Shop.Billing;\n",
                "using Acme.Shop.Pricing;\n",
                "using static Acme.Shop.Pricing.Tax;\n",
                "using TaxAlias = Acme.Shop.Pricing.Tax;\n",
                "using System;\n",
                "\n",
                "namespace Acme.Shop.App;\n",
                "\n",
                "public class Program\n",
                "{\n",
                "    public string Note = \"Acme.Shop.Billing.Tax\";\n",
                "    public int Run(string name)\n",
                "    {\n",
                "        var t = Type.GetType(\"Acme.Shop.Billing.Tax, Acme.Shop\");\n",
                "        var d = Type.GetType($\"Acme.Shop.Billing.{name}\");\n",
                "        return Calc(Rate) + (t == d ? 0 : 1);\n",
                "    }\n",
                "}\n",
            )
        );

        // Part B: Block-scoped namespace under `src/` with a remaining sibling file in `Acme.Billing`:
        // `using Acme.Billing;` becomes a wildcard review item (NOT rewritten), while `using static`
        // IS rewritten, and both inbound & outbound same-namespace implicit refs are flagged.
        let (dir2, ws2) = workspace(&[
            (
                "src/Acme/Billing/Tax.cs",
                concat!(
                    "namespace Acme.Billing\n",
                    "{\n",
                    "    public class Tax\n",
                    "    {\n",
                    "        public static int Calc(int n) => n + Helper.Bonus;\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "src/Acme/Billing/Helper.cs",
                concat!(
                    "namespace Acme.Billing\n",
                    "{\n",
                    "    public class Helper\n",
                    "    {\n",
                    "        public const int Bonus = 1;\n",
                    "        public static int Total(int n) => Tax.Calc(n);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "src/Acme/App/Runner.cs",
                concat!(
                    "using Acme.Billing;\n",
                    "using static Acme.Billing.Tax;\n",
                    "\n",
                    "namespace Acme.App\n",
                    "{\n",
                    "    public class Runner\n",
                    "    {\n",
                    "        public int Run() => Calc(Helper.Bonus);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ]);

        let plan2 = plan_move(
            &ws2,
            "src/Acme/Billing/Tax.cs",
            "src/Acme/Pricing/Tax.cs",
            true,
        )
        .unwrap();
        assert!(
            plan2
                .review
                .iter()
                .any(|r| r.file == "src/Acme/App/Runner.cs"
                    && r.specifier == "Acme.Billing"
                    && r.reason.contains("wildcard")),
            "shared namespace `using` must be flagged as wildcard: {:?}",
            plan2.review
        );
        assert!(
            plan2
                .review
                .iter()
                .any(|r| r.file == "src/Acme/Billing/Helper.cs"
                    && r.specifier == "Tax"
                    && r.reason.contains("same-namespace")),
            "inbound same-namespace ref must be flagged: {:?}",
            plan2.review
        );
        assert!(
            plan2
                .review
                .iter()
                .any(|r| r.file == "src/Acme/Pricing/Tax.cs"
                    && r.specifier == "Helper"
                    && r.reason.contains("same-namespace")),
            "outbound same-namespace ref must be flagged: {:?}",
            plan2.review
        );
        apply_move(&ws2, &plan2).unwrap();
        assert!(
            fs::read_to_string(dir2.path().join("src/Acme/Pricing/Tax.cs"))
                .unwrap()
                .starts_with("namespace Acme.Pricing\n{\n")
        );
        assert_eq!(
            fs::read_to_string(dir2.path().join("src/Acme/App/Runner.cs")).unwrap(),
            concat!(
                "using Acme.Billing;\n",
                "using static Acme.Pricing.Tax;\n",
                "\n",
                "namespace Acme.App\n",
                "{\n",
                "    public class Runner\n",
                "    {\n",
                "        public int Run() => Calc(Helper.Bonus);\n",
                "    }\n",
                "}\n",
            )
        );

        // Invalid C# namespace segment (hyphen) flags manual review with 0 edits.
        let bad = plan_move(
            &ws2,
            "src/Acme/Pricing/Tax.cs",
            "src/Acme/bad-ns/Tax.cs",
            true,
        )
        .unwrap();
        assert_eq!(bad.total_edits(), 0);
        assert!(
            bad.review
                .iter()
                .any(|r| r.reason.contains("invalid C# identifier")),
            "{:?}",
            bad.review
        );

        // Cross-language move (.cs -> .java) is refused.
        assert!(
            plan_move(
                &ws2,
                "src/Acme/Pricing/Tax.cs",
                "src/Acme/Pricing/Tax.java",
                true
            )
            .is_err()
        );
    }

    #[test]
    fn elixir_move_rewrites_require_file_detects_module_conventions_and_flags_directives_and_mix_exs()
     {
        let (dir, ws) = workspace(&[
            (
                "mix.exs",
                concat!(
                    "defmodule Shop.MixProject do\n",
                    "  use Mix.Project\n",
                    "\n",
                    "  def project do\n",
                    "    [app: :shop, elixirc_paths: [\"lib\", \"test/support\"]]\n",
                    "  end\n",
                    "\n",
                    "  def application do\n",
                    "    [mod: {Shop.Billing.Tax, []}]\n",
                    "  end\n",
                    "end\n",
                ),
            ),
            (
                "lib/shop/billing/money.exs",
                "defmodule Shop.Billing.Money do\n  def cents(n), do: n * 100\nend\n",
            ),
            (
                "lib/shop/billing/tax.ex",
                concat!(
                    "Code.require_file(\"./money.exs\", __DIR__)\n",
                    "# Code.require_file(\"./money.exs\", __DIR__)\n",
                    "defmodule Shop.Billing.Tax do\n",
                    "  def calc(n), do: n + 1\n",
                    "end\n",
                ),
            ),
            (
                "lib/shop/checkout.ex",
                concat!(
                    "defmodule Shop.Checkout do\n",
                    "  alias Shop.Billing.Tax\n",
                    "  alias Shop.Billing.{Tax, Money}\n",
                    "  import Shop.Billing.Tax\n",
                    "  use Shop.Billing.Tax\n",
                    "  require Shop.Billing.Tax\n",
                    "  Code.require_file(\"billing/tax.ex\", __DIR__)\n",
                    "  Code.require_file(Path.expand(\"billing/tax.ex\", __DIR__))\n",
                    "  Code.require_file(\"lib/shop/billing/tax.ex\")\n",
                    "  def load(dir), do: Code.require_file(\"#{dir}/tax.ex\", __DIR__)\n",
                    "end\n",
                ),
            ),
            (
                "test/support/factory.exs",
                "defmodule Shop.Factory do\n  def build, do: :ok\nend\n",
            ),
        ]);

        let before = snapshot(dir.path());
        let plan = plan_move(
            &ws,
            "lib/shop/billing/tax.ex",
            "lib/shop/pricing/tax.ex",
            true,
        )
        .unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(plan.rewriting);
        assert_eq!(plan.language, "Elixir");

        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "lib/shop/pricing/tax.ex"
                    && r.specifier == "Shop.Billing.Tax"
                    && r.reason.contains("Shop.Pricing.Tax")),
            "conventional module mismatch must be flagged: {:?}",
            plan.review
        );
        for directive in ["alias", "import", "use", "require"] {
            assert!(
                plan.review.iter().any(|r| r.file == "lib/shop/checkout.ex"
                    && r.specifier == "Shop.Billing.Tax"
                    && r.reason.contains(directive)),
                "missing `{directive}` review flag: {:?}",
                plan.review
            );
        }
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "lib/shop/checkout.ex" && r.reason.contains("interpolated")),
            "dynamic Code.require_file must be flagged: {:?}",
            plan.review
        );
        assert!(
            plan.review
                .iter()
                .any(|r| r.file == "mix.exs" && r.specifier == "Shop.Billing.Tax"),
            "mix.exs module ref must be flagged: {:?}",
            plan.review
        );

        // Syntax-gate rollback on broken Elixir edit.
        let mut broken = plan.clone();
        broken.files[0].edits[0].new = "bad\" (unclosed".to_owned();
        let err = apply_move(&ws, &broken).unwrap_err().to_string();
        assert!(err.contains("0 files changed"), "{err}");
        assert_eq!(snapshot(dir.path()), before);

        // Apply valid plan and verify inbound/outbound Code.require_file rewrites.
        apply_move(&ws, &plan).unwrap();
        assert!(!dir.path().join("lib/shop/billing/tax.ex").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("lib/shop/pricing/tax.ex")).unwrap(),
            concat!(
                "Code.require_file(\"../billing/money.exs\", __DIR__)\n",
                "# Code.require_file(\"./money.exs\", __DIR__)\n",
                "defmodule Shop.Billing.Tax do\n",
                "  def calc(n), do: n + 1\n",
                "end\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("lib/shop/checkout.ex")).unwrap(),
            concat!(
                "defmodule Shop.Checkout do\n",
                "  alias Shop.Billing.Tax\n",
                "  alias Shop.Billing.{Tax, Money}\n",
                "  import Shop.Billing.Tax\n",
                "  use Shop.Billing.Tax\n",
                "  require Shop.Billing.Tax\n",
                "  Code.require_file(\"pricing/tax.ex\", __DIR__)\n",
                "  Code.require_file(Path.expand(\"pricing/tax.ex\", __DIR__))\n",
                "  Code.require_file(\"lib/shop/pricing/tax.ex\")\n",
                "  def load(dir), do: Code.require_file(\"#{dir}/tax.ex\", __DIR__)\n",
                "end\n",
            )
        );

        // Moving out of `test/support` flags `mix.exs` `elixirc_paths` coverage change.
        let support_plan = plan_move(
            &ws,
            "test/support/factory.exs",
            "test/helpers/factory.exs",
            true,
        )
        .unwrap();
        assert!(
            support_plan
                .review
                .iter()
                .any(|r| r.file == "mix.exs" && r.specifier == "test/support"),
            "mix.exs path coverage change must be flagged: {:?}",
            support_plan.review
        );

        // Cross-language move (.ex -> .rb) is refused.
        assert!(
            plan_move(
                &ws,
                "lib/shop/pricing/tax.ex",
                "lib/shop/pricing/tax.rb",
                true
            )
            .is_err()
        );
    }

    #[test]
    fn swift_move_handles_swiftpm_targets_flags_package_manifest_and_cross_target_with_rollback() {
        let (dir, ws) = workspace(&[
            (
                "Package.swift",
                concat!(
                    "// swift-tools-version: 5.9\n",
                    "import PackageDescription\n",
                    "\n",
                    "let package = Package(\n",
                    "    name: \"Shop\",\n",
                    "    targets: [\n",
                    "        .target(\n",
                    "            name: \"Billing\",\n",
                    "            exclude: [\"Legacy.swift\"],\n",
                    "            sources: [\"Tax.swift\", \"Helper.swift\"]\n",
                    "        ),\n",
                    "        .target(name: \"Pricing\", dependencies: [\"Billing\"]),\n",
                    "        .testTarget(name: \"BillingTests\", dependencies: [\"Billing\"]),\n",
                    "    ]\n",
                    ")\n",
                ),
            ),
            (
                "Sources/Billing/Tax.swift",
                concat!(
                    "public struct Tax {\n",
                    "    public static func calc(_ n: Int) -> Int { n + 1 }\n",
                    "}\n",
                ),
            ),
            (
                "Sources/Billing/Helper.swift",
                "func helperRun() -> Int {\n    Tax.calc(2)\n}\n",
            ),
            ("Sources/Billing/Legacy.swift", "let legacy = 0\n"),
            (
                "Sources/Pricing/Engine.swift",
                "import Billing\n\nfunc total() -> Int {\n    Tax.calc(3)\n}\n",
            ),
            (
                "Tests/BillingTests/TaxTests.swift",
                "@testable import Billing\n\nfunc testCalc() {\n    _ = Tax.calc(4)\n}\n",
            ),
        ]);

        // 1. Intra-target move within `Sources/Billing/...`: flags explicit `sources:` entry
        //    in `Package.swift`, does NOT flag cross-target move, and leaves files untouched on dry-run.
        let before = snapshot(dir.path());
        let intra = plan_move(
            &ws,
            "Sources/Billing/Tax.swift",
            "Sources/Billing/Core/Tax.swift",
            true,
        )
        .unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(intra.rewriting);
        assert_eq!(intra.language, "Swift");
        assert!(
            intra.review.iter().any(|r| r.file == "Package.swift"
                && r.specifier == "Tax.swift"
                && r.reason.contains("sources:")),
            "Package.swift explicit `sources:` entry must be flagged: {:?}",
            intra.review
        );
        assert!(
            !intra
                .review
                .iter()
                .any(|r| r.reason.contains("across SwiftPM targets")),
            "intra-target move must not report cross-target flag: {:?}",
            intra.review
        );

        // 2. Syntax-gate rollback on broken Swift edit: abort with 0 files changed.
        let mut broken = intra.clone();
        let orig = fs::read_to_string(dir.path().join("Sources/Billing/Tax.swift")).unwrap();
        let end = orig.find("Tax").unwrap() + 3;
        broken.files.push(FileEdits {
            path: "Sources/Billing/Tax.swift".to_owned(),
            moved: true,
            digest: digest(orig.as_bytes()),
            original: orig,
            edits: vec![Edit {
                bytes: end - 3..end,
                line: 1,
                old: "Tax".to_owned(),
                new: "Tax {{{".to_owned(),
            }],
        });
        let gate_err = apply_move(&ws, &broken).unwrap_err().to_string();
        assert!(gate_err.contains("0 files changed"), "{gate_err}");
        assert_eq!(snapshot(dir.path()), before);

        // 3. Explicit `exclude:` entry in `Package.swift` is flagged.
        let excl = plan_move(
            &ws,
            "Sources/Billing/Legacy.swift",
            "Sources/Billing/Archive/Legacy.swift",
            true,
        )
        .unwrap();
        assert!(
            excl.review.iter().any(|r| r.file == "Package.swift"
                && r.specifier == "Legacy.swift"
                && r.reason.contains("exclude:")),
            "Package.swift `exclude:` entry must be flagged: {:?}",
            excl.review
        );

        // 4. Cross-target move (`Sources/Billing/Tax.swift` -> `Sources/Pricing/Tax.swift`):
        //    flags cross-target boundary, `import Billing`, `@testable import Billing`,
        //    and same-target implicit ref in `Helper.swift`.
        let cross = plan_move(
            &ws,
            "Sources/Billing/Tax.swift",
            "Sources/Pricing/Tax.swift",
            true,
        )
        .unwrap();
        assert_eq!(snapshot(dir.path()), before);
        assert!(
            cross
                .review
                .iter()
                .any(|r| r.file == "Sources/Pricing/Tax.swift"
                    && r.specifier == "Billing -> Pricing"
                    && r.reason.contains("across SwiftPM targets")),
            "cross-target boundary must be flagged: {:?}",
            cross.review
        );
        assert!(
            cross.review.iter().any(
                |r| r.file == "Sources/Pricing/Engine.swift" && r.specifier == "import Billing"
            ),
            "import Billing in Pricing must be flagged: {:?}",
            cross.review
        );
        assert!(
            cross
                .review
                .iter()
                .any(|r| r.file == "Tests/BillingTests/TaxTests.swift"
                    && r.specifier == "@testable import Billing"),
            "@testable import Billing in tests must be flagged: {:?}",
            cross.review
        );
        assert!(
            cross
                .review
                .iter()
                .any(|r| r.file == "Sources/Billing/Helper.swift"
                    && r.specifier == "Tax"
                    && r.reason.contains("same-target")),
            "same-target implicit ref in Helper.swift must be flagged: {:?}",
            cross.review
        );

        // 5. Apply intra-target move cleanly, and verify clean SwiftPM target without explicit
        //    `sources:`/`exclude:` moves with zero review warnings.
        apply_move(&ws, &intra).unwrap();
        assert!(!dir.path().join("Sources/Billing/Tax.swift").exists());
        assert!(dir.path().join("Sources/Billing/Core/Tax.swift").is_file());

        let (dir2, ws2) = workspace(&[
            (
                "Package.swift",
                concat!(
                    "// swift-tools-version: 5.9\n",
                    "import PackageDescription\n",
                    "let package = Package(name: \"Clean\", targets: [.target(name: \"Core\")])\n",
                ),
            ),
            ("Sources/Core/Money.swift", "public struct Money {}\n"),
        ]);
        let clean = plan_move(
            &ws2,
            "Sources/Core/Money.swift",
            "Sources/Core/Models/Money.swift",
            true,
        )
        .unwrap();
        assert!(clean.rewriting);
        assert_eq!(clean.total_edits(), 0);
        assert!(clean.review.is_empty(), "{:?}", clean.review);
        apply_move(&ws2, &clean).unwrap();
        assert!(
            dir2.path()
                .join("Sources/Core/Models/Money.swift")
                .is_file()
        );

        // Cross-language move (.swift -> .c) is refused.
        assert!(
            plan_move(
                &ws2,
                "Sources/Core/Models/Money.swift",
                "Sources/Core/Models/Money.c",
                true
            )
            .is_err()
        );
    }

    #[test]
    fn go_broken_multibyte_import_at_eof_does_not_panic() {
        let broken = "package main\n\nimport \"foo/é";
        let tree = parse_tree(Grammar::Go, broken).unwrap();
        assert!(go_imports(&tree, broken).is_empty());

        let (_dir, ws) = workspace(&[
            ("go.mod", "module example.com/demo\n\ngo 1.22\n"),
            ("pkg/a/a.go", "package a\n\nfunc One() int { return 1 }\n"),
            ("cmd/broken.go", broken),
        ]);
        let plan = plan_move(&ws, "pkg/a/a.go", "pkg/b/a.go", true).unwrap();
        assert_eq!(plan.old, "pkg/a/a.go");
        assert_eq!(plan.new, "pkg/b/a.go");
    }
}
