use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command as Cli};
use serde::Deserialize;
use tempfile::NamedTempFile;

use justless_core::workspace::{Workspace, lock_state};
pub use justless_syntax::snapshot::Snapshot;
#[cfg(test)]
use justless_syntax::snapshot::entry_range;
pub use justless_syntax::snapshot::revision_for;
use justless_syntax::snapshot::{
    CoalescedSpan, Row, clipped, has_windows_drive_prefix, needs_outline, split_expand_selectors,
    split_selector,
};
use justless_syntax::syntax_check::{self, Change, Verdict};

mod rename;

pub use rename::*;

fn file() -> Arg<'static> {
    Arg::new("file").required(true)
}
fn revision() -> Arg<'static> {
    Arg::new("revision")
        .long("revision")
        .value_name("REV")
        .help("Revision from the outline")
}
fn session_arg() -> Arg<'static> {
    Arg::new("session")
        .long("session")
        .takes_value(true)
        .value_name("NAME")
        .help("Print only what changed since this session read the file")
}
fn fresh_arg() -> Arg<'static> {
    Arg::new("fresh")
        .long("fresh")
        .help("Print full output even when this session already saw it")
}

pub fn commands() -> Vec<Cli<'static>> {
    vec![
        Cli::new("read")
            .about("Read a small file, or outline files or directories")
            .arg(Arg::new("file").required(true).multiple_values(true))
            .arg(Arg::new("outline").long("outline"))
            .arg(
                Arg::new("shell-range")
                    .long("shell-range")
                    .value_name("A-B|+N")
                    .hidden(true)
                    .conflicts_with_all(&["outline", "json", "match", "kind", "after", "depth"]),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .help("Return a structured outline"),
            )
            .arg(
                Arg::new("shell-object")
                    .long("shell-object")
                    .value_name("ID")
                    .hidden(true)
                    .requires("shell-range"),
            )
            .arg(
                Arg::new("shell-numbered")
                    .long("shell-numbered")
                    .value_name("cat|nl")
                    .possible_values(["cat", "nl"])
                    .hidden(true)
                    .requires("shell-range"),
            )
            .arg(
                Arg::new("shell-session")
                    .long("shell-session")
                    .value_name("ID")
                    .hidden(true)
                    .requires("shell-range"),
            )
            .arg(
                Arg::new("match")
                    .long("match")
                    .alias("filter")
                    .value_name("TEXT")
                    .help("Keep entries matching TEXT (use a|b for multiple terms)"),
            )
            .arg(
                Arg::new("kind")
                    .long("kind")
                    .value_name("KIND")
                    .help("Keep entries of KIND (use a|b for multiple kinds)"),
            )
            .arg(
                Arg::new("after")
                    .long("after")
                    .value_name("REF")
                    .help("Continue after this revision-bound entry"),
            )
            .arg(
                Arg::new("depth")
                    .long("depth")
                    .takes_value(true)
                    .value_name("N")
                    .help("Maximum directory recursion depth"),
            )
            .arg(session_arg())
            .arg(fresh_arg())
            .arg(justless_core::cli_args::number(
                "limit",
                "40",
                "Maximum entries per page",
            ))
            .arg(justless_core::cli_args::budget().alias("max-bytes")),
        Cli::new("expand")
            .about("Print the exact source bytes for a symbol, outline reference or line range")
            .arg(
                Arg::new("file")
                    .value_name("FILE [SELECTOR] | FILE:SELECTOR...")
                    .required(true)
                    .multiple_values(true),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .help("Include the edit reference, source lines and revision"),
            )
            .arg(revision())
            .arg(session_arg())
            .arg(fresh_arg()),
        Cli::new("edit")
            .about("Replace or insert at verified source locations")
            .arg(file())
            .arg(
                Arg::new("selector")
                    .required_unless_present("batch")
                    .conflicts_with("batch"),
            )
            .arg(revision())
            .arg(
                Arg::new("before")
                    .long("before")
                    .conflicts_with_all(&["after", "batch"]),
            )
            .arg(Arg::new("after").long("after").conflicts_with("batch"))
            .arg(
                Arg::new("batch")
                    .long("batch")
                    .help("Read a JSON array of edits against one snapshot"),
            )
            .arg(
                Arg::new("replacement-file")
                    .long("replacement-file")
                    .value_name("PATH")
                    .help("Read replacement text or batch JSON from a file instead of stdin"),
            )
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .help("Print a unified diff and leave the source untouched"),
            )
            .arg(
                Arg::new("allow-parse-errors")
                    .long("allow-parse-errors")
                    .help("Write an edit that leaves the file unparseable"),
            ),
    ]
}

/// Splits a `FILE:SELECTOR` batch argument while preserving Windows drive
/// prefixes (`C:\path\file.rs:L1-10`), `::` symbol paths (`file.rs:Foo::bar`),
/// and Unix filenames that contain colons.
fn split_file_selector<'a>(
    ws: &Workspace,
    spec: &'a str,
    root_given: bool,
) -> Option<(&'a str, &'a str)> {
    let start = if has_windows_drive_prefix(spec) { 3 } else { 0 };
    let bytes = spec.as_bytes();
    let mut fallback = None;
    for i in start..bytes.len() {
        if bytes[i] != b':' {
            continue;
        }
        let left = &spec[..i];
        let right = &spec[i + 1..];
        if left.is_empty() || right.is_empty() {
            continue;
        }
        if workspace_file(ws, left, root_given)
            .and_then(|file| ws.source_path(&file))
            .is_ok()
        {
            return Some((left, right));
        }
        let prev_colon = i > 0 && bytes[i - 1] == b':';
        let next_colon = bytes.get(i + 1) == Some(&b':');
        if fallback.is_none() && !prev_colon && !next_colon {
            fallback = Some((left, right));
        }
    }
    fallback
}

/// Parses positional arguments to `expand` into `(file, selector)` pairs and
/// whether cross-file batch formatting (`=== FILE ===`) applies.
fn parse_expand_targets<'a>(
    ws: &Workspace,
    raw: &[&'a str],
    root_given: bool,
) -> Result<(Vec<(&'a str, &'a str)>, bool)> {
    match raw {
        [] => bail!("missing file and selector"),
        [only] => {
            if workspace_file(ws, only, root_given)
                .and_then(|file| ws.source_path(&file))
                .is_err()
                && let Some(pair) = split_file_selector(ws, only, root_given)
            {
                return Ok((vec![pair], false));
            }
            bail!(
                "missing selector; use `expand FILE SELECTOR` or `expand FILE1:SEL1 FILE2:SEL2 ...`"
            );
        }
        [first, second] => {
            // Preserve standard 2-arg `expand FILE SEL` whenever `first` is an
            // existing workspace file or cannot be split cleanly with `second`.
            if workspace_file(ws, first, root_given)
                .and_then(|file| ws.source_path(&file))
                .is_ok()
            {
                return Ok((vec![(first, second)], false));
            }
            if let (Some(a), Some(b)) = (
                split_file_selector(ws, first, root_given),
                split_file_selector(ws, second, root_given),
            ) {
                return Ok((vec![a, b], true));
            }
            Ok((vec![(first, second)], false))
        }
        many => {
            let mut pairs = Vec::with_capacity(many.len());
            for &spec in many {
                let pair = split_file_selector(ws, spec, root_given).with_context(|| {
                    format!("expected FILE:SELECTOR in batch expand, got `{spec}`")
                })?;
                pairs.push(pair);
            }
            Ok((pairs, true))
        }
    }
}

/// Strips safe Windows extended-length verbatim prefixes (`\\?\C:\...`,
/// `\\?\UNC\...`) so canonicalized paths match `ws.root`.
fn normalize_windows_verbatim_path(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    match justless_core::workspace::normalize_windows_verbatim_str(text) {
        std::borrow::Cow::Borrowed(same) if same.len() == text.len() => path,
        std::borrow::Cow::Borrowed(trimmed) => PathBuf::from(trimmed),
        std::borrow::Cow::Owned(normalized) => PathBuf::from(normalized),
    }
}

/// Canonicalizes `path` and strips safe Windows extended-length verbatim
/// prefixes so the result matches `ws.root`.
pub(crate) fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    if cfg!(windows) {
        Ok(normalize_windows_verbatim_path(canonical))
    } else {
        Ok(canonical)
    }
}

/// Refuses a workspace-relative path with a `.justless` component (or, when
/// `allow_git` is false, a `.git` component) at any depth.
fn reject_reserved_path(path: &str, allow_git: bool) -> Result<()> {
    if let Some(part) = path.split(['/', '\\']).find(|part| {
        part.eq_ignore_ascii_case(".justless") || (!allow_git && part.eq_ignore_ascii_case(".git"))
    }) {
        bail!("{path} is inside {part}/, which is reserved");
    }
    Ok(())
}

/// Rejects any symlink component in `candidate` that either lies inside
/// `ws_root` (before `lexical_path` or `canonicalize()` can hide `link/..` or
/// `./link_dir/stdout`) or jumps from outside `ws_root` to a target strictly
/// below `ws_root` (such as `../ext_to_link_dir/stdout`). Symlinked parents
/// above `ws_root` (like macOS `/tmp -> /private/tmp`) and an external alias
/// pointing directly to `ws_root` itself remain allowed.
fn reject_symlinks_in_path(ws_root: &Path, candidate: &Path, raw: &str) -> Result<()> {
    let mut cur = PathBuf::new();
    let mut inside = false;
    for part in candidate.components() {
        if matches!(part, Component::CurDir) {
            continue;
        }
        cur.push(part);
        if matches!(part, Component::ParentDir) {
            inside = canonicalize_clean(&cur)
                .is_ok_and(|canon| canon == ws_root || canon.starts_with(ws_root));
            continue;
        }
        if fs::symlink_metadata(&cur).is_ok_and(|meta| meta.file_type().is_symlink()) {
            let canon = canonicalize_clean(&cur).ok();
            if inside && canon.as_deref().is_some_and(|c| !c.starts_with(ws_root)) {
                bail!("{raw} is outside the workspace");
            }
            if inside
                || canon
                    .as_deref()
                    .is_some_and(|c| c != ws_root && c.starts_with(ws_root))
            {
                bail!("expected a workspace file or directory: {raw}");
            }
        }
        if !inside
            && (cur == ws_root || canonicalize_clean(&cur).is_ok_and(|canon| canon == ws_root))
        {
            inside = true;
        }
    }
    Ok(())
}

pub fn reject_workspace_symlinks(
    ws_root: &Path,
    joined: &Path,
    lexical: &Path,
    raw: &str,
) -> Result<()> {
    reject_symlinks_in_path(ws_root, joined, raw)?;
    if lexical != joined {
        reject_symlinks_in_path(ws_root, lexical, raw)?;
    }
    Ok(())
}

/// FILE as a workspace-relative name. A bare path comes from the current
/// directory like a shell path and falls back to the workspace root. With
/// `--root`, as hooks pass it, a bare path is root-relative first. Paths that
/// start with `./` or `../`, and absolute paths, always resolve from the
/// current directory.
pub fn workspace_file(ws: &Workspace, file: &str, root_given: bool) -> Result<String> {
    let path = Path::new(file);
    let bare = path
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    if bare && ws.cwd == ws.root {
        return Ok(file.to_owned());
    }
    let joined = ws.cwd.join(path);
    let mut local = lexical_path(&joined);
    reject_workspace_symlinks(&ws.root, &joined, &local, file)?;
    // Resolve the directory, such as macOS's /tmp, but not a linked file.
    if let (Some(parent), Some(name)) = (local.parent(), local.file_name())
        && let Ok(parent) = canonicalize_clean(parent)
    {
        local = parent.join(name);
    }
    let relative = local
        .strip_prefix(&ws.root)
        .ok()
        .and_then(Path::to_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    if !bare {
        return relative.with_context(|| format!("{file} is outside the workspace"));
    }
    let Some(relative) = relative else {
        return Ok(file.to_owned());
    };
    let up = "../".repeat(
        ws.cwd
            .strip_prefix(&ws.root)
            .map_or(0, |dir| dir.iter().count()),
    );
    Ok(
        match (
            ws.source_path(&relative).is_ok(),
            ws.source_path(file).is_ok(),
            root_given,
        ) {
            (true, false, _) | (false, false, false) => relative,
            (false, true, _) => file.to_owned(),
            (true, true, false) => {
                eprintln!(
                    "justless: {file} is {relative}; use {up}{file} for the workspace root's file"
                );
                relative
            }
            (true, true, true) => {
                eprintln!(
                    "justless: {file} is the workspace root's file; use ./{file} for {relative}"
                );
                file.to_owned()
            }
            (false, false, true) => file.to_owned(),
        },
    )
}

fn common_dir_prefix(paths: &[&str]) -> String {
    fn dir_of(path: &str) -> &str {
        path.rfind('/').map_or("", |i| &path[..=i])
    }
    let Some((first, rest)) = paths.split_first() else {
        return String::new();
    };
    let mut common = dir_of(first);
    for path in rest {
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
    common.to_owned()
}

/// Returns a hoistable `base: <dir>/` prefix for multi-file `read_many` output
/// when >= 2 files share a >= 2-segment directory prefix and hoisting strictly
/// saves bytes over repeating the prefix in every `=== FILE ===` header.
fn hoistable_read_prefix(paths: &[String]) -> Option<String> {
    if paths.len() < 2 {
        return None;
    }
    if paths
        .iter()
        .any(|path| justless_core::workspace::display_path(path) != *path)
    {
        return None;
    }
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let common = common_dir_prefix(&refs);
    let depth = common
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .count();
    if depth < 2 {
        return None;
    }
    let base_line_bytes = "base: ".len() + common.len() + 1;
    let repeated_bytes = paths.len() * common.len();
    (base_line_bytes < repeated_bytes).then_some(common)
}

fn read_many_resolved(ws: &Workspace, resolved: &[String], args: &ArgMatches) -> Result<()> {
    ensure!(
        args.value_of("shell-range").is_none(),
        "--shell-range applies to a single file"
    );
    ensure!(
        args.value_of("after").is_none(),
        "--after applies to a single file"
    );
    let total_budget = justless_core::cli_args::context_budget(ws, args)?;
    let outline_forced = ["outline", "json", "match", "kind", "limit"]
        .iter()
        .any(|id| args.occurrences_of(id) > 0);
    let filter = args.value_of("match").unwrap_or("");
    let kind = args.value_of("kind").unwrap_or("");
    let limit = justless_core::cli_args::read_num(args, "limit", 1)?;
    let json_mode = args.is_present("json");
    let fresh = args.is_present("fresh");
    let mut memory = justless_state::seen::Memory::open(ws, args.value_of("session"), fresh);
    let can_dedup_outline = !json_mode
        && filter.is_empty()
        && kind.is_empty()
        && args.occurrences_of("limit") == 0
        && args.occurrences_of("budget") == 0;

    let base_prefix = if json_mode {
        None
    } else {
        hoistable_read_prefix(resolved)
    };

    let mut remaining = total_budget;
    let mut json_files = Vec::new();
    let mut text_out = String::new();
    if let Some(base) = &base_prefix {
        let line = format!("base: {base}\n");
        remaining = remaining.saturating_sub(line.len());
        text_out.push_str(&line);
    }

    for (idx, file) in resolved.iter().enumerate() {
        let left = resolved.len() - idx;
        let share = (remaining / left).max(256);
        let header_name = base_prefix
            .as_deref()
            .and_then(|base| file.strip_prefix(base))
            .unwrap_or(file.as_str());
        let mut source = Snapshot::open(ws, file)?;
        let digest = justless_state::capture::source_digest(source.text.as_bytes());
        if !json_mode && !outline_forced && source.text.len() <= share {
            let header = format!("=== {header_name} ===\n");
            let full_hint = format!(
                "full: {} read {} --fresh",
                ws.invocation().files,
                justless_core::workspace::shell_text(file)
            );
            let deduped = if let Some(mem) = memory.as_mut()
                && !source.text.is_empty()
            {
                mem.show_range(
                    file,
                    &source.revision,
                    &source.text,
                    1,
                    source.line_count(),
                    &source.text,
                    fresh,
                    &full_hint,
                )
            } else {
                None
            };
            text_out.push_str(&header);
            if let Some(short) = deduped {
                text_out.push_str(&short);
                remaining = remaining.saturating_sub(header.len() + short.len());
            } else {
                text_out.push_str(&source.text);
                if !source.text.ends_with('\n') {
                    text_out.push('\n');
                }
                let lines = source.text.lines().count();
                if lines > 0 {
                    justless_state::history::saw_expand(
                        ws,
                        file,
                        1,
                        lines,
                        digest,
                        source.text.len() as u64,
                    );
                }
                remaining = remaining.saturating_sub(header.len() + source.text.len());
            }
            continue;
        }
        source.index(file)?;
        let page = source.page_filtered(filter, kind, None, limit, share)?;
        if json_mode {
            let mut value = serde_json::to_value(&page)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("file".into(), serde_json::Value::String(file.clone()));
            }
            let shown_bytes = serde_json::to_vec(&value)?.len() as u64;
            justless_state::history::saw_outline_measured(
                ws,
                file,
                digest,
                source.text.len() as u64,
                shown_bytes,
            );
            remaining = remaining.saturating_sub(shown_bytes as usize);
            json_files.push(value);
        } else {
            let header = format!("=== {header_name} ===\n");
            let rendered = page.display();
            let full_hint = format!(
                "full outline: {} read {} --outline --fresh",
                ws.invocation().files,
                justless_core::workspace::shell_text(file)
            );
            let deduped = if can_dedup_outline && let Some(mem) = memory.as_mut() {
                mem.saw_outline(file, &source.revision, &rendered, fresh, &full_hint)
            } else {
                None
            };
            text_out.push_str(&header);
            if let Some(notice) = deduped {
                text_out.push_str(&notice);
                remaining = remaining.saturating_sub(header.len() + notice.len());
            } else {
                let used = header.len() + rendered.len();
                text_out.push_str(&rendered);
                justless_state::history::saw_outline_measured(
                    ws,
                    file,
                    digest,
                    source.text.len() as u64,
                    rendered.len() as u64,
                );
                remaining = remaining.saturating_sub(used);
            }
        }
    }

    if json_mode {
        let encoded = serde_json::to_vec(&serde_json::json!({ "files": json_files }))?;
        io::stdout().lock().write_all(&encoded)?;
    } else {
        print!("{text_out}");
    }
    if let Some(mem) = memory {
        mem.save(ws);
    }
    Ok(())
}

/// Target resolved for `justless read`: either a workspace file or a workspace
/// directory to render as a budgeted code skeleton.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadTarget {
    File(String),
    Dir {
        /// Workspace-relative directory using `/`; empty string for workspace root.
        relative: String,
        /// Canonical on-disk path strictly inside `ws.root`.
        canonical: PathBuf,
    },
}

/// Minimum per-file floor (header + ~2–3 declarations + truncation line) used when
/// choosing how many files fit fairly into a directory skeleton budget.
const SKELETON_MIN_PER_FILE: usize = 220;

/// Cap on files parsed eagerly during an unfiltered directory walk of a very
/// large tree; remaining files are still counted in totals and summarized.
const SKELETON_MAX_EAGER_PARSE: usize = 512;

pub fn lexical_path(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    clean
}

fn path_to_slash_string(path: &Path) -> Option<String> {
    path.components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

/// Checks whether `raw`, resolved from `base`, names an existing directory
/// strictly inside `ws.root` without crossing symlinks.
///
/// Returns:
/// - `Ok(Some((relative, canonical)))` when it is a valid workspace directory
/// - `Ok(None)` when it is a regular file or does not exist
/// - `Err(_)` when it escapes the workspace or traverses a symlink
fn workspace_dir_at(
    ws: &Workspace,
    base: &Path,
    raw: &str,
    bare: bool,
) -> Result<Option<(String, PathBuf)>> {
    ensure!(!raw.is_empty(), "expected a workspace file or directory");
    let joined = base.join(raw);
    let mut local = lexical_path(&joined);
    reject_workspace_symlinks(&ws.root, &joined, &local, raw)?;
    if let (Some(parent), Some(name)) = (local.parent(), local.file_name())
        && let Ok(parent) = canonicalize_clean(parent)
    {
        local = parent.join(name);
    }
    let Ok(rel) = local.strip_prefix(&ws.root) else {
        if !bare {
            bail!("{raw} is outside the workspace");
        }
        return Ok(None);
    };
    let rel_buf = rel.to_path_buf();
    if fs::symlink_metadata(&local).is_err() {
        return Ok(None);
    }
    let canonical = canonicalize_clean(&local).with_context(|| format!("open {raw}"))?;
    ensure!(
        canonical.starts_with(&ws.root),
        "{raw} is outside the workspace"
    );
    if canonical.is_dir() {
        let rel_str =
            path_to_slash_string(&rel_buf).with_context(|| format!("{raw} is not valid UTF-8"))?;
        return Ok(Some((rel_str, canonical)));
    }
    Ok(None)
}

fn resolve_read_target(ws: &Workspace, raw: &str, root_given: bool) -> Result<ReadTarget> {
    let target = resolve_read_target_inner(ws, raw, root_given)?;
    let rel = match &target {
        ReadTarget::File(file) => file.as_str(),
        ReadTarget::Dir { relative, .. } => relative.as_str(),
    };
    reject_reserved_path(rel, true)?;
    Ok(target)
}

fn resolve_read_target_inner(ws: &Workspace, raw: &str, root_given: bool) -> Result<ReadTarget> {
    let path = Path::new(raw);
    let bare = !raw.is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !bare {
        if let Some((relative, canonical)) = workspace_dir_at(ws, &ws.cwd, raw, false)? {
            return Ok(ReadTarget::Dir {
                relative,
                canonical,
            });
        }
        return Ok(ReadTarget::File(workspace_file(ws, raw, root_given)?));
    }
    if ws.cwd == ws.root {
        if let Some((relative, canonical)) = workspace_dir_at(ws, &ws.root, raw, true)? {
            return Ok(ReadTarget::Dir {
                relative,
                canonical,
            });
        }
        return Ok(ReadTarget::File(raw.to_owned()));
    }
    // Check cwd and root in the same precedence order as `workspace_file`.
    let cwd_rel = ws
        .cwd
        .strip_prefix(&ws.root)
        .ok()
        .map(|sub| sub.join(path))
        .and_then(|p| path_to_slash_string(&p));
    let cwd_is_file = cwd_rel
        .as_deref()
        .is_some_and(|rel| ws.source_path(rel).is_ok());
    let root_is_file = ws.source_path(raw).is_ok();
    if cwd_is_file && root_is_file {
        return Ok(ReadTarget::File(workspace_file(ws, raw, root_given)?));
    }
    let bases: [(&Path, bool); 2] = if root_given {
        [(&ws.root, root_is_file), (&ws.cwd, cwd_is_file)]
    } else {
        [(&ws.cwd, cwd_is_file), (&ws.root, root_is_file)]
    };
    for (base, is_file) in bases {
        if is_file {
            return Ok(ReadTarget::File(workspace_file(ws, raw, root_given)?));
        }
        if let Some((relative, canonical)) = workspace_dir_at(ws, base, raw, true)? {
            return Ok(ReadTarget::Dir {
                relative,
                canonical,
            });
        }
    }
    Ok(ReadTarget::File(workspace_file(ws, raw, root_given)?))
}

fn is_excluded_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".hg" | ".svn" | ".justless" | "target" | "node_modules" | ".venv" | "__pycache__"
    )
}

fn is_lockfile(name: &str) -> bool {
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "Pipfile.lock"
            | "uv.lock"
            | "pdm.lock"
            | "composer.lock"
            | "Gemfile.lock"
            | "go.sum"
            | "flake.lock"
            | "mix.lock"
            | "pubspec.lock"
            | "Podfile.lock"
            | "Package.resolved"
            | "gradle.lockfile"
            | "packages.lock.json"
            | "paket.lock"
            | "deno.lock"
            | "shrinkwrap.yaml"
            | "terraform.lock.hcl"
            | ".terraform.lock.hcl"
    )
}

fn looks_binary_file(path: &Path) -> bool {
    let mut head = [0u8; 8192];
    justless_core::text::open_regular(path)
        .and_then(|mut file| file.read(&mut head))
        .map_or(true, |n| head[..n].contains(&0))
}

/// Builds a `Gitignore` matcher covering ignore files from `ws.root` down to
/// `dir_canonical.parent()` (strictly within `ws.root`, so ancestor ignore
/// rules outside the workspace never leak in). `dir_canonical` itself and its
/// subdirectories are handled natively by `ignore::WalkBuilder`.
fn build_ancestor_ignores(
    ws: &Workspace,
    dir_canonical: &Path,
) -> Result<ignore::gitignore::Gitignore> {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(&ws.root);
    let git_exclude = ws.root.join(".git").join("info").join("exclude");
    if git_exclude.is_file() {
        let _ = builder.add(&git_exclude);
    }
    let Ok(rel) = dir_canonical.strip_prefix(&ws.root) else {
        return Ok(builder.build()?);
    };
    let components: Vec<_> = rel.components().collect();
    if components.is_empty() {
        // `dir_canonical == ws.root`; WalkBuilder handles `ws.root` itself.
        return Ok(builder.build()?);
    }
    let mut current = ws.root.clone();
    for (idx, part) in components.iter().enumerate() {
        for name in [".gitignore", ".justlessignore"] {
            let candidate = current.join(name);
            if candidate.is_file()
                && let Some(err) = builder.add(&candidate)
            {
                return Err(err).with_context(|| format!("read {}", candidate.display()));
            }
        }
        if idx + 1 < components.len() {
            current.push(part);
        }
    }
    Ok(builder.build()?)
}

/// Discovers all eligible non-binary, non-lockfile, non-ignored workspace files
/// under `dir_canonical`, sorted deterministically by `/`-normalized path.
fn collect_dir_files(
    ws: &Workspace,
    dir_rel: &str,
    dir_canonical: &Path,
    max_depth: Option<usize>,
) -> Result<Vec<String>> {
    if !dir_rel.is_empty() && dir_rel.split('/').any(is_excluded_dir) {
        return Ok(Vec::new());
    }
    let cap = ws.settings()?.max_file_bytes;
    let ancestor_ignores = build_ancestor_ignores(ws, dir_canonical)?;
    let mut walker = ignore::WalkBuilder::new(dir_canonical);
    walker
        .hidden(false)
        .require_git(false)
        .parents(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .add_custom_ignore_filename(".justlessignore")
        .follow_links(false);
    if let Some(depth) = max_depth {
        walker.max_depth(Some(depth));
    }
    walker.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        if is_dir && is_excluded_dir(&entry.file_name().to_string_lossy()) {
            return false;
        }
        !ancestor_ignores
            .matched_path_or_any_parents(entry.path(), is_dir)
            .is_ignore()
    });

    let mut files = Vec::new();
    for entry in walker.build() {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        if is_lockfile(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(rel_path) = entry.path().strip_prefix(&ws.root) else {
            continue;
        };
        let Some(rel) = path_to_slash_string(rel_path) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let Ok(real) = ws.source_path(&rel) else {
            continue;
        };
        let Ok(meta) = real.metadata() else {
            continue;
        };
        if meta.len() > cap || looks_binary_file(&real) {
            continue;
        }
        files.push(rel);
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn is_entrypoint_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    matches!(
        base,
        "lib.rs"
            | "mod.rs"
            | "main.rs"
            | "index.ts"
            | "index.tsx"
            | "index.js"
            | "index.mjs"
            | "__init__.py"
            | "main.go"
            | "README.md"
    )
}

fn path_structural_hint(path: &str) -> u8 {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if is_entrypoint_file(path) {
        return 4;
    }
    match ext.as_deref() {
        Some(
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "java" | "kt"
            | "kts" | "swift" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "cs" | "rb" | "php"
            | "scala" | "ex" | "exs" | "dart" | "zig" | "lua" | "jl" | "groovy" | "sql" | "tf"
            | "hcl" | "sh" | "bash" | "ps1",
        ) => 3,
        Some("md" | "markdown" | "mdx" | "toml" | "yaml" | "yml" | "json" | "ipynb") => 2,
        _ => 1,
    }
}

fn structural_priority(rel_path: &str, snapshot: &Snapshot, rows: &[Row]) -> (u8, usize, usize) {
    let real_decls = rows
        .iter()
        .filter(|row| {
            !(matches!(
                row.kind.as_str(),
                "import" | "imports" | "modules" | "constants" | "text"
            ) || (row.kind == "module" && row.signature.ends_with(" inner)")))
        })
        .count();
    let non_text = rows.iter().filter(|row| row.kind != "text").count();
    let tier = if (snapshot.is_rust || snapshot.grammar.is_some()) && real_decls > 0 {
        3
    } else if (snapshot.is_markdown || non_text > 0) && !rows.is_empty() {
        2
    } else if !rows.is_empty() {
        1
    } else {
        0
    };
    let entry_boost = usize::from(is_entrypoint_file(rel_path)) * 100;
    (tier, real_decls + entry_boost, snapshot.line_count())
}

struct SkeletonCandidate {
    /// Workspace-relative file path (with `/`).
    file: String,
    /// Display path relative to hoisted directory/base prefix.
    rel_path: String,
    revision: String,
    digest: String,
    lines: usize,
    raw_bytes: usize,
    parse_error: Option<String>,
    /// Slimmed, folded rows (up to `--limit`).
    rows: Vec<Row>,
    /// Total matching/folded rows before `--limit`.
    total_rows: usize,
    /// Structural priority `(tier, decl_score, lines)` for fair selection.
    priority: (u8, usize, usize),
}

impl SkeletonCandidate {
    fn header_line(&self) -> String {
        format!(
            "=== {} ({} lines) · rev {} ===\n",
            self.rel_path, self.lines, self.revision
        )
    }

    fn parse_error_line(&self) -> Option<String> {
        self.parse_error
            .as_deref()
            .map(|err| format!("{}\n", clipped(err, 160)))
    }

    fn full_bytes(&self) -> usize {
        let mut size = self.header_line().len();
        if let Some(err) = self.parse_error_line() {
            size += err.len();
        }
        for row in &self.rows {
            size += row.display().len();
        }
        size += skeleton_trunc_line(self.rows.len(), self.total_rows).len();
        size
    }

    fn min_useful_bytes(&self) -> usize {
        let mut size = self.header_line().len();
        if let Some(err) = self.parse_error_line() {
            size += err.len();
        }
        if let Some(first) = self.rows.first() {
            size += first.display().len();
            size += skeleton_trunc_line(1, self.total_rows).len();
        } else {
            size += skeleton_trunc_line(0, self.total_rows).len();
        }
        size
    }
}

struct OmittedSummaryEntry {
    file: String,
    rel_path: String,
    lines: usize,
    raw_bytes: usize,
    total_entries: usize,
    priority: (u8, usize, usize),
}

fn skeleton_row_priority(row: &Row) -> u8 {
    let is_public = row.signature.starts_with("pub ")
        || row.signature.starts_with("pub(")
        || row.signature.starts_with("export ")
        || row.signature == "export"
        || row.signature.starts_with("public ");
    match row.kind.as_str() {
        "import" | "imports" | "modules" => 0,
        "module" if row.signature.ends_with(" inner)") => 1,
        "constants" | "text" => 1,
        "struct" | "enum" | "trait" | "interface" | "class" | "union" | "type" | "table"
        | "protocol" | "record" | "object" | "schema" | "view" => {
            if is_public {
                6
            } else {
                5
            }
        }
        "operation" | "path" | "job" | "stage" | "server" | "upstream" => 5,
        "h1" | "h2" => 5,
        "h3" | "section" | "index" | "alter" | "trigger" | "procedure" | "recipe" | "target"
        | "template" | "location" => 4,
        "cell" if row.name.contains("[error:") => 6,
        "md" | "cell" => 4,
        "function" | "method" => {
            if is_public {
                5
            } else if !row.name.contains("::") {
                4
            } else {
                3
            }
        }
        "module" | "namespace" => 3,
        "constant" | "const" | "static" | "variable" if is_public => 3,
        _ => 2,
    }
}

struct SelectedSkeletonFile {
    candidate_idx: usize,
    shown_rows: Vec<Row>,
    rendered_rows: Vec<String>,
    /// True when `shown_rows` is an unbroken prefix `0..shown_rows.len()` of `candidate.rows`.
    contiguous_prefix: bool,
}

struct SkeletonAllocation {
    header: String,
    base_line: String,
    shown: Vec<SelectedSkeletonFile>,
    omitted: Vec<OmittedSummaryEntry>,
    omitted_summary_line: Option<String>,
    next_line: Option<String>,
}

fn skeleton_header_line(
    target_label: &str,
    shown: usize,
    total_files: usize,
    total_lines: usize,
    total_bytes: u64,
    filter: &str,
    kind: &str,
) -> String {
    let raw = justless_state::history::human_bytes(total_bytes);
    let mut line = format!(
        "skeleton {target_label} · {shown}/{total_files} files · {total_lines} lines ({raw} raw)"
    );
    if !filter.is_empty() {
        line.push_str(&format!(" · match \"{filter}\""));
    }
    if !kind.is_empty() {
        line.push_str(&format!(" · kind \"{kind}\""));
    }
    line.push('\n');
    line
}

fn skeleton_trunc_line(shown: usize, total: usize) -> String {
    if shown >= total {
        String::new()
    } else {
        format!("… +{} more ({shown}/{total})\n", total - shown)
    }
}

fn format_omitted_footer(
    omitted: &[OmittedSummaryEntry],
    filtered: bool,
    inv_files: &str,
    max_bytes: usize,
) -> (Option<String>, Option<String>) {
    if omitted.is_empty() || max_bytes < 24 {
        return (None, None);
    }
    let count = omitted.len();
    let rem_lines: usize = omitted.iter().map(|e| e.lines).sum();
    let rem_bytes: u64 = omitted.iter().map(|e| e.raw_bytes as u64).sum();
    let noun = match (!filtered, count == 1) {
        (true, true) => "file",
        (true, false) => "files",
        (false, true) => "matching file",
        (false, false) => "matching files",
    };
    let mut ranked: Vec<usize> = (0..omitted.len()).collect();
    ranked.sort_by(|&a, &b| {
        omitted[b]
            .priority
            .cmp(&omitted[a].priority)
            .then_with(|| omitted[a].file.cmp(&omitted[b].file))
    });
    let top_file = &omitted[ranked[0]].file;
    let next_candidate = format!(
        "Next: {inv_files} read {} --outline\n",
        justless_core::workspace::shell_text(top_file)
    );
    let base_summary = if rem_lines > 0 {
        format!(
            "… +{count} more {noun} ({rem_lines} lines, {} raw)",
            justless_state::history::human_bytes(rem_bytes)
        )
    } else {
        format!(
            "… +{count} more {noun} ({} raw)",
            justless_state::history::human_bytes(rem_bytes)
        )
    };
    let next_line =
        (next_candidate.len() + base_summary.len() < max_bytes).then_some(next_candidate.clone());
    let summary_cap = max_bytes.saturating_sub(next_line.as_ref().map_or(0, String::len));
    if base_summary.len() >= summary_cap {
        let minimal = format!("… +{count} more {noun}\n");
        let summary = (minimal.len() <= summary_cap).then_some(minimal);
        return (summary, next_line);
    }
    // Append highest-priority omitted filenames while staying within `summary_cap`.
    let mut line = base_summary;
    let mut listed = 0usize;
    for (pos, &idx) in ranked.iter().enumerate() {
        let entry = &omitted[idx];
        let item = if entry.lines > 0 {
            format!("{} ({}L)", entry.rel_path, entry.lines)
        } else {
            entry.rel_path.clone()
        };
        let sep = if pos == 0 { ": " } else { ", " };
        let tail_count = omitted.len() - (pos + 1);
        let tail = if tail_count > 0 {
            format!(", +{tail_count} more")
        } else {
            String::new()
        };
        if line.len() + sep.len() + item.len() + tail.len() < summary_cap {
            line.push_str(sep);
            line.push_str(&item);
            listed += 1;
        } else {
            break;
        }
    }
    let unlisted = omitted.len().saturating_sub(listed);
    if listed > 0 && unlisted > 0 {
        let tail = format!(", +{unlisted} more");
        if line.len() + tail.len() < summary_cap {
            line.push_str(&tail);
        }
    }
    line.push('\n');
    (Some(line), next_line)
}

fn clip_row_to_fit(row: &Row, max_bytes: usize) -> Option<(Row, String)> {
    let mut slim = row.clone();
    slim.signature.clear();
    let rendered = slim.display();
    if rendered.len() <= max_bytes {
        return Some((slim, rendered));
    }
    let overhead = rendered.len().saturating_sub(slim.name.len());
    if overhead >= max_bytes {
        return None;
    }
    let allowed_name = max_bytes - overhead;
    slim.name = clipped(&slim.name, allowed_name);
    let rendered = slim.display();
    (rendered.len() <= max_bytes).then_some((slim, rendered))
}

#[allow(clippy::too_many_arguments)]
fn allocate_skeleton(
    candidates: &[SkeletonCandidate],
    unparsed_omitted: &[OmittedSummaryEntry],
    target_label: &str,
    base_line: String,
    total_files: usize,
    total_lines: usize,
    total_bytes: u64,
    filter: &str,
    kind: &str,
    per_file_limit: Option<usize>,
    budget: usize,
    inv_files: &str,
) -> SkeletonAllocation {
    let is_filtered = !filter.is_empty() || !kind.is_empty();
    if candidates.is_empty() {
        let header = skeleton_header_line(
            target_label,
            0,
            total_files,
            total_lines,
            total_bytes,
            filter,
            kind,
        );
        let omitted: Vec<OmittedSummaryEntry> = unparsed_omitted
            .iter()
            .map(|e| OmittedSummaryEntry {
                file: e.file.clone(),
                rel_path: e.rel_path.clone(),
                lines: e.lines,
                raw_bytes: e.raw_bytes,
                total_entries: e.total_entries,
                priority: e.priority,
            })
            .collect();
        let footer_cap = budget.saturating_sub(header.len() + base_line.len());
        let (omitted_summary_line, next_line) =
            format_omitted_footer(&omitted, is_filtered, inv_files, footer_cap);
        return SkeletonAllocation {
            header,
            base_line,
            shown: Vec::new(),
            omitted,
            omitted_summary_line,
            next_line,
        };
    }

    // Fast path: every candidate fits with all its rows (respecting `--limit`) and no unparsed files remain.
    if unparsed_omitted.is_empty()
        && per_file_limit.is_none_or(|lim| candidates.iter().all(|c| c.rows.len() <= lim))
    {
        let header = skeleton_header_line(
            target_label,
            candidates.len(),
            total_files,
            total_lines,
            total_bytes,
            filter,
            kind,
        );
        let full_total = header.len()
            + base_line.len()
            + candidates
                .iter()
                .map(SkeletonCandidate::full_bytes)
                .sum::<usize>();
        if full_total <= budget {
            let shown = candidates
                .iter()
                .enumerate()
                .map(|(idx, c)| SelectedSkeletonFile {
                    candidate_idx: idx,
                    rendered_rows: c.rows.iter().map(Row::display).collect(),
                    shown_rows: c.rows.clone(),
                    contiguous_prefix: true,
                })
                .collect();
            return SkeletonAllocation {
                header,
                base_line,
                shown,
                omitted: Vec::new(),
                omitted_summary_line: None,
                next_line: None,
            };
        }
    }

    // Budgeted path: select the most structural files fairly, then fill rows round-robin.
    let mut ranked: Vec<usize> = (0..candidates.len()).collect();
    ranked.sort_by(|&a, &b| {
        candidates[b]
            .priority
            .cmp(&candidates[a].priority)
            .then_with(|| candidates[a].file.cmp(&candidates[b].file))
    });

    let max_header_len = skeleton_header_line(
        target_label,
        candidates.len(),
        total_files,
        total_lines,
        total_bytes,
        filter,
        kind,
    )
    .len();
    let overhead = max_header_len + base_line.len();
    let avail_all = budget.saturating_sub(overhead);

    // Reserve footer space if we already have unparsed files or won't fit every file's floor.
    let all_floor: usize = candidates
        .iter()
        .map(|c| {
            c.min_useful_bytes()
                .max(SKELETON_MIN_PER_FILE.min(c.full_bytes()))
        })
        .sum();
    let will_omit = !unparsed_omitted.is_empty() || all_floor > avail_all;
    let footer_reserve = if will_omit {
        (budget / 4).clamp(64, 300).min(avail_all / 2)
    } else if budget >= 256 {
        96.min(avail_all / 4)
    } else {
        0
    };
    let select_budget = avail_all.saturating_sub(footer_reserve);

    // Scale the per-file admission floor down under very tight budgets so one
    // large file cannot monopolize a 512 B skeleton while dozens of siblings exist.
    let target_floor = SKELETON_MIN_PER_FILE.min(select_budget / 2).max(120);
    let mut admitted_ranked: Vec<usize> = Vec::new();
    let mut floor_used = 0usize;
    for &idx in &ranked {
        let c = &candidates[idx];
        let floor = c.min_useful_bytes().max(target_floor.min(c.full_bytes()));
        if floor_used + floor <= select_budget {
            floor_used += floor;
            admitted_ranked.push(idx);
        } else {
            break;
        }
    }
    // Under very tight budgets, fall back to fitting at least header + 1 row (or header).
    if admitted_ranked.is_empty() {
        for &idx in &ranked {
            let need = candidates[idx].min_useful_bytes();
            if floor_used + need <= select_budget {
                floor_used += need;
                admitted_ranked.push(idx);
            } else {
                break;
            }
        }
    }
    if admitted_ranked.is_empty() {
        let first = ranked[0];
        let base_need = candidates[first].header_line().len()
            + candidates[first]
                .parse_error_line()
                .as_deref()
                .map_or(0, str::len)
            + skeleton_trunc_line(0, candidates[first].total_rows).len();
        if base_need <= avail_all {
            admitted_ranked.push(first);
        }
    }

    // Build omitted list and ensure headers + zero-row trunc lines + footer fit strictly.
    let build_omitted = |admitted: &[usize]| -> Vec<OmittedSummaryEntry> {
        let admitted_set: BTreeSet<usize> = admitted.iter().copied().collect();
        let mut omitted: Vec<OmittedSummaryEntry> = candidates
            .iter()
            .enumerate()
            .filter(|(idx, _)| !admitted_set.contains(idx))
            .map(|(_, c)| OmittedSummaryEntry {
                file: c.file.clone(),
                rel_path: c.rel_path.clone(),
                lines: c.lines,
                raw_bytes: c.raw_bytes,
                total_entries: c.total_rows,
                priority: c.priority,
            })
            .collect();
        for extra in unparsed_omitted {
            omitted.push(OmittedSummaryEntry {
                file: extra.file.clone(),
                rel_path: extra.rel_path.clone(),
                lines: extra.lines,
                raw_bytes: extra.raw_bytes,
                total_entries: extra.total_entries,
                priority: extra.priority,
            });
        }
        omitted.sort_by(|a, b| a.file.cmp(&b.file));
        omitted
    };

    let mut omitted = build_omitted(&admitted_ranked);
    let mut header = skeleton_header_line(
        target_label,
        admitted_ranked.len(),
        total_files,
        total_lines,
        total_bytes,
        filter,
        kind,
    );
    let mut footer_cap = if !omitted.is_empty() {
        (budget / 4)
            .clamp(48, 300)
            .min(budget.saturating_sub(header.len() + base_line.len()))
    } else {
        0
    };
    let (mut omitted_summary_line, mut next_line) =
        format_omitted_footer(&omitted, is_filtered, inv_files, footer_cap);

    loop {
        let footer_bytes = omitted_summary_line.as_deref().map_or(0, str::len)
            + next_line.as_deref().map_or(0, str::len);
        let headers_and_trunc: usize = admitted_ranked
            .iter()
            .map(|&idx| {
                let c = &candidates[idx];
                c.header_line().len()
                    + c.parse_error_line().as_deref().map_or(0, str::len)
                    + skeleton_trunc_line(0, c.total_rows).len()
            })
            .sum();
        if header.len() + base_line.len() + headers_and_trunc + footer_bytes <= budget
            || admitted_ranked.is_empty()
        {
            break;
        }
        // Drop the lowest-priority admitted file to omitted and recompute.
        admitted_ranked.pop();
        omitted = build_omitted(&admitted_ranked);
        header = skeleton_header_line(
            target_label,
            admitted_ranked.len(),
            total_files,
            total_lines,
            total_bytes,
            filter,
            kind,
        );
        footer_cap = (budget / 4)
            .clamp(48, 300)
            .min(budget.saturating_sub(header.len() + base_line.len()));
        (omitted_summary_line, next_line) =
            format_omitted_footer(&omitted, is_filtered, inv_files, footer_cap);
    }

    // Re-sort admitted files into deterministic path order for readable tree output.
    admitted_ranked.sort_unstable();

    let fixed_footer = omitted_summary_line.as_deref().map_or(0, str::len)
        + next_line.as_deref().map_or(0, str::len);
    // When all files are shown, reserve space for a single `Next:` hint if any file truncates.
    let trunc_next_reserve = if omitted.is_empty() && budget >= 256 {
        let longest_next = admitted_ranked
            .iter()
            .map(|&idx| {
                format!(
                    "Next: {inv_files} read {} --outline\n",
                    justless_core::workspace::shell_text(&candidates[idx].file)
                )
                .len()
            })
            .max()
            .unwrap_or(0);
        longest_next.min(budget.saturating_sub(header.len() + base_line.len()) / 4)
    } else {
        0
    };
    let body_budget =
        budget.saturating_sub(header.len() + base_line.len() + fixed_footer + trunc_next_reserve);

    // For each admitted file, order rows by structural priority (when unfiltered)
    // so tight budgets surface public types, traits, classes and functions before
    // imports and private constants; selected rows are re-sorted back into source
    // line order after allocation.
    struct FillSlot {
        candidate_idx: usize,
        row_order: Vec<usize>,
        cursor: usize,
        picked: Vec<(usize, Row, String)>,
    }

    let mut slots: Vec<FillSlot> = admitted_ranked
        .iter()
        .map(|&idx| {
            let c = &candidates[idx];
            let mut order: Vec<usize> = (0..c.rows.len()).collect();
            if !is_filtered {
                order.sort_by(|&a, &b| {
                    skeleton_row_priority(&c.rows[b])
                        .cmp(&skeleton_row_priority(&c.rows[a]))
                        .then_with(|| a.cmp(&b))
                });
            }
            FillSlot {
                candidate_idx: idx,
                row_order: order,
                cursor: 0,
                picked: Vec::new(),
            }
        })
        .collect();
    let mut total_used: usize = slots
        .iter()
        .map(|slot| {
            let c = &candidates[slot.candidate_idx];
            c.header_line().len()
                + c.parse_error_line().as_deref().map_or(0, str::len)
                + skeleton_trunc_line(0, c.total_rows).len()
        })
        .sum();

    // Fair round-robin row filling: every file gets 1 row per pass until full, limit, or budget ends.
    loop {
        let mut progressed = false;
        for slot in &mut slots {
            if per_file_limit.is_some_and(|lim| slot.picked.len() >= lim) {
                continue;
            }
            let c = &candidates[slot.candidate_idx];
            let mut skipped_structural = false;
            while slot.cursor < slot.row_order.len() {
                let row_idx = slot.row_order[slot.cursor];
                let row = &c.rows[row_idx];
                if !is_filtered && skipped_structural && skeleton_row_priority(row) < 2 {
                    slot.cursor = slot.row_order.len();
                    break;
                }
                let rendered = row.display();
                let k = slot.picked.len();
                let old_trunc = skeleton_trunc_line(k, c.total_rows).len();
                let new_trunc = skeleton_trunc_line(k + 1, c.total_rows).len();
                let new_total = total_used + rendered.len() + new_trunc - old_trunc;
                slot.cursor += 1;
                if new_total <= body_budget {
                    slot.picked.push((row_idx, row.clone(), rendered));
                    total_used = new_total;
                    progressed = true;
                    break;
                } else if k == 0 {
                    let max_row_bytes =
                        (body_budget + old_trunc).saturating_sub(total_used + new_trunc);
                    if let Some((slim, slim_str)) = clip_row_to_fit(row, max_row_bytes) {
                        let slim_total = total_used + slim_str.len() + new_trunc - old_trunc;
                        if slim_total <= body_budget {
                            slot.picked.push((row_idx, slim, slim_str));
                            total_used = slim_total;
                            progressed = true;
                            break;
                        }
                    }
                } else if skeleton_row_priority(row) >= 2 {
                    skipped_structural = true;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    let shown: Vec<SelectedSkeletonFile> = slots
        .into_iter()
        .map(|mut slot| {
            slot.picked.sort_by_key(|(row_idx, _, _)| *row_idx);
            let contiguous_prefix = slot
                .picked
                .iter()
                .enumerate()
                .all(|(pos, (row_idx, _, _))| pos == *row_idx);
            let mut shown_rows = Vec::with_capacity(slot.picked.len());
            let mut rendered_rows = Vec::with_capacity(slot.picked.len());
            for (_, row, rendered) in slot.picked {
                shown_rows.push(row);
                rendered_rows.push(rendered);
            }
            SelectedSkeletonFile {
                candidate_idx: slot.candidate_idx,
                shown_rows,
                rendered_rows,
                contiguous_prefix,
            }
        })
        .collect();

    // If all files were shown but at least one was truncated, suggest expanding the most-truncated file.
    if omitted.is_empty()
        && let Some(most_truncated) = shown
            .iter()
            .filter_map(|slot| {
                let c = &candidates[slot.candidate_idx];
                let rem = c.total_rows.saturating_sub(slot.shown_rows.len());
                (rem > 0).then_some((rem, &c.file))
            })
            .max_by(|(rem_a, file_a), (rem_b, file_b)| {
                rem_a.cmp(rem_b).then_with(|| file_b.cmp(file_a))
            })
    {
        let hint = format!(
            "Next: {inv_files} read {} --outline\n",
            justless_core::workspace::shell_text(most_truncated.1)
        );
        if header.len() + base_line.len() + total_used + hint.len() <= budget {
            next_line = Some(hint);
        }
    }

    SkeletonAllocation {
        header,
        base_line,
        shown,
        omitted,
        omitted_summary_line,
        next_line,
    }
}

fn format_target_label(targets: &[ReadTarget]) -> String {
    let label_one = |target: &ReadTarget| match target {
        ReadTarget::Dir { relative, .. } => {
            if relative.is_empty() {
                "./".to_owned()
            } else {
                format!("{relative}/")
            }
        }
        ReadTarget::File(file) => file.clone(),
    };
    if targets.len() <= 3 {
        targets.iter().map(label_one).collect::<Vec<_>>().join(", ")
    } else {
        format!(
            "{}, {}, +{} more",
            label_one(&targets[0]),
            label_one(&targets[1]),
            targets.len() - 2
        )
    }
}

struct SkeletonOptions<'a> {
    budget: usize,
    filter: &'a str,
    kind: &'a str,
    limit: Option<usize>,
    max_depth: Option<usize>,
    json_mode: bool,
    fresh: bool,
    can_dedup: bool,
}

struct SkeletonOutput {
    bytes: Vec<u8>,
}

fn build_skeleton_output(
    ws: &Workspace,
    targets: &[ReadTarget],
    opts: &SkeletonOptions<'_>,
    mut memory: Option<&mut justless_state::seen::Memory>,
) -> Result<SkeletonOutput> {
    // Collect explicit files (which must open cleanly) and discovered dir files (skip unreadable/binary).
    let mut explicit_files = BTreeSet::new();
    let mut all_files = BTreeSet::new();
    for target in targets {
        match target {
            ReadTarget::File(file) => {
                explicit_files.insert(file.clone());
                all_files.insert(file.clone());
            }
            ReadTarget::Dir {
                relative,
                canonical,
            } => {
                for file in collect_dir_files(ws, relative, canonical, opts.max_depth)? {
                    all_files.insert(file);
                }
            }
        }
    }

    let ordered_files: Vec<String> = all_files.into_iter().collect();
    let target_label = format_target_label(targets);
    let (strip_prefix, emit_base_line) = match targets {
        [ReadTarget::Dir { relative, .. }] => {
            let prefix = (!relative.is_empty()).then(|| format!("{relative}/"));
            (prefix, false)
        }
        _ => {
            let hoisted = hoistable_read_prefix(&ordered_files);
            let emit = !opts.json_mode && hoisted.is_some();
            (hoisted, emit)
        }
    };
    let display_rel = |file: &str| -> String {
        strip_prefix
            .as_deref()
            .and_then(|base| file.strip_prefix(base))
            .unwrap_or(file)
            .to_owned()
    };

    // For very large unfiltered trees, prioritize structural paths for eager parsing
    // while still counting total files and raw bytes across the entire directory.
    let is_filtered = !opts.filter.is_empty() || !opts.kind.is_empty();
    let parse_set: BTreeSet<usize> =
        if ordered_files.len() <= SKELETON_MAX_EAGER_PARSE || is_filtered {
            (0..ordered_files.len()).collect()
        } else {
            let mut by_hint: Vec<usize> = (0..ordered_files.len()).collect();
            by_hint.sort_by(|&a, &b| {
                let exp_a = explicit_files.contains(&ordered_files[a]);
                let exp_b = explicit_files.contains(&ordered_files[b]);
                exp_b
                    .cmp(&exp_a)
                    .then_with(|| {
                        path_structural_hint(&ordered_files[b])
                            .cmp(&path_structural_hint(&ordered_files[a]))
                    })
                    .then_with(|| ordered_files[a].cmp(&ordered_files[b]))
            });
            by_hint.into_iter().take(SKELETON_MAX_EAGER_PARSE).collect()
        };

    let mut total_files = 0usize;
    let mut total_lines = 0usize;
    let mut total_bytes = 0u64;
    let mut candidates = Vec::new();
    let mut unparsed_omitted = Vec::new();

    for (idx, file) in ordered_files.iter().enumerate() {
        if !parse_set.contains(&idx) {
            if let Ok(path) = ws.source_path(file)
                && let Ok(meta) = path.metadata()
            {
                let raw_bytes = meta.len() as usize;
                total_files += 1;
                total_bytes += meta.len();
                unparsed_omitted.push(OmittedSummaryEntry {
                    file: file.clone(),
                    rel_path: display_rel(file),
                    lines: 0,
                    raw_bytes,
                    total_entries: 0,
                    priority: (path_structural_hint(file), 0, 0),
                });
            }
            continue;
        }
        let mut source = match Snapshot::open(ws, file) {
            Ok(snap) => snap,
            Err(err) if explicit_files.contains(file) => return Err(err),
            Err(_) => continue,
        };
        let raw_bytes = source.text.len();
        let lines = source.line_count();
        let digest = justless_state::capture::source_digest(source.text.as_bytes());
        total_files += 1;
        total_lines += lines;
        total_bytes += raw_bytes as u64;
        source.index(file)?;
        let rows = source.skeleton_rows_filtered(opts.filter, opts.kind);
        let total_rows = rows.len();
        if is_filtered && rows.is_empty() {
            continue;
        }
        let rel_path = display_rel(file);
        let priority = structural_priority(&rel_path, &source, &rows);
        candidates.push(SkeletonCandidate {
            file: file.clone(),
            rel_path,
            revision: source.revision,
            digest,
            lines,
            raw_bytes,
            parse_error: source.parse_error,
            rows,
            total_rows,
            priority,
        });
    }

    let inv_files = ws.invocation().files;
    let base_line = if emit_base_line {
        strip_prefix
            .as_deref()
            .map_or_else(String::new, |base| format!("base: {base}\n"))
    } else {
        String::new()
    };
    let allocation = allocate_skeleton(
        &candidates,
        &unparsed_omitted,
        &target_label,
        base_line,
        total_files,
        total_lines,
        total_bytes,
        opts.filter,
        opts.kind,
        opts.limit,
        opts.budget,
        &inv_files,
    );

    if opts.json_mode {
        let mut json_files = Vec::with_capacity(allocation.shown.len());
        for slot in &allocation.shown {
            let c = &candidates[slot.candidate_idx];
            let omitted_entries = c.total_rows.saturating_sub(slot.shown_rows.len());
            let truncated = omitted_entries > 0;
            let next = if truncated && slot.contiguous_prefix {
                slot.shown_rows
                    .last()
                    .map(|row| format!("{}#{}", c.revision, row.end_id.unwrap_or(row.id)))
            } else {
                None
            };
            let mut obj = serde_json::Map::new();
            obj.insert("file".into(), serde_json::Value::String(c.file.clone()));
            obj.insert(
                "rel_path".into(),
                serde_json::Value::String(c.rel_path.clone()),
            );
            obj.insert(
                "revision".into(),
                serde_json::Value::String(c.revision.clone()),
            );
            obj.insert("lines".into(), serde_json::json!(c.lines));
            obj.insert("bytes".into(), serde_json::json!(c.raw_bytes));
            obj.insert("total_entries".into(), serde_json::json!(c.total_rows));
            if let Some(err) = &c.parse_error {
                obj.insert(
                    "parse_error".into(),
                    serde_json::Value::String(clipped(err, 240)),
                );
            }
            obj.insert("entries".into(), serde_json::to_value(&slot.shown_rows)?);
            obj.insert("truncated".into(), serde_json::json!(truncated));
            obj.insert("omitted_entries".into(), serde_json::json!(omitted_entries));
            obj.insert("next".into(), serde_json::to_value(next)?);
            let value = serde_json::Value::Object(obj);
            let shown_bytes = serde_json::to_vec(&value)?.len() as u64;
            justless_state::history::saw_outline_measured(
                ws,
                &c.file,
                c.digest.clone(),
                c.raw_bytes as u64,
                shown_bytes,
            );
            json_files.push(value);
        }
        let json_omitted: Vec<serde_json::Value> = allocation
            .omitted
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "file": entry.file,
                    "rel_path": entry.rel_path,
                    "lines": entry.lines,
                    "bytes": entry.raw_bytes,
                    "total_entries": entry.total_entries,
                })
            })
            .collect();
        let target_names: Vec<String> = targets
            .iter()
            .map(|t| match t {
                ReadTarget::Dir { relative, .. } => {
                    if relative.is_empty() {
                        "./".to_owned()
                    } else {
                        format!("{relative}/")
                    }
                }
                ReadTarget::File(file) => file.clone(),
            })
            .collect();
        let mut root = serde_json::Map::new();
        root.insert("mode".into(), serde_json::json!("skeleton"));
        root.insert("targets".into(), serde_json::json!(target_names));
        if let Some(base) = &strip_prefix {
            root.insert("base".into(), serde_json::json!(base));
        }
        root.insert("budget".into(), serde_json::json!(opts.budget));
        root.insert("shown_files".into(), serde_json::json!(json_files.len()));
        root.insert("total_files".into(), serde_json::json!(total_files));
        root.insert("total_lines".into(), serde_json::json!(total_lines));
        root.insert("total_bytes".into(), serde_json::json!(total_bytes));
        if !opts.filter.is_empty() {
            root.insert("match".into(), serde_json::json!(opts.filter));
        }
        if !opts.kind.is_empty() {
            root.insert("kind".into(), serde_json::json!(opts.kind));
        }
        if let Some(depth) = opts.max_depth {
            root.insert("depth".into(), serde_json::json!(depth));
        }
        root.insert("files".into(), serde_json::Value::Array(json_files));
        root.insert(
            "omitted_files".into(),
            serde_json::Value::Array(json_omitted),
        );
        let bytes = serde_json::to_vec(&serde_json::Value::Object(root))?;
        return Ok(SkeletonOutput { bytes });
    }

    // Text rendering with strict `<= budget` enforcement and optional session dedup.
    let mut out = String::new();
    if allocation.header.len() <= opts.budget {
        out.push_str(&allocation.header);
    } else {
        out.push_str(&clipped(
            allocation.header.trim_end_matches('\n'),
            opts.budget.saturating_sub(1),
        ));
        if out.len() < opts.budget {
            out.push('\n');
        }
    }
    if !allocation.base_line.is_empty() && out.len() + allocation.base_line.len() <= opts.budget {
        out.push_str(&allocation.base_line);
    }
    if candidates.is_empty() && is_filtered && total_files > 0 {
        let none = "no matching entries\n";
        if out.len() + none.len() <= opts.budget {
            out.push_str(none);
        }
    }

    for slot in &allocation.shown {
        let c = &candidates[slot.candidate_idx];
        let mut section = c.header_line();
        if let Some(err) = c.parse_error_line() {
            section.push_str(&err);
        }
        for row_str in &slot.rendered_rows {
            section.push_str(row_str);
        }
        let complete = slot.shown_rows.len() == c.total_rows && c.parse_error.is_none();
        if !complete {
            section.push_str(&skeleton_trunc_line(slot.shown_rows.len(), c.total_rows));
        }
        let deduped = if opts.can_dedup
            && complete
            && let Some(mem) = memory.as_deref_mut()
        {
            let full_hint = format!(
                "full outline: {inv_files} read {} --outline --fresh",
                justless_core::workspace::shell_text(&c.file)
            );
            mem.saw_outline(&c.file, &c.revision, &section, opts.fresh, &full_hint)
        } else {
            None
        };
        let emitted = match deduped {
            Some(notice) if notice.len() <= section.len() => notice,
            _ => {
                justless_state::history::saw_outline_measured(
                    ws,
                    &c.file,
                    c.digest.clone(),
                    c.raw_bytes as u64,
                    section.len() as u64,
                );
                section
            }
        };
        if out.len() + emitted.len() <= opts.budget {
            out.push_str(&emitted);
        }
    }
    if let Some(summary) = &allocation.omitted_summary_line
        && out.len() + summary.len() <= opts.budget
    {
        out.push_str(summary);
    }
    if let Some(next) = &allocation.next_line
        && out.len() + next.len() <= opts.budget
    {
        out.push_str(next);
    }

    Ok(SkeletonOutput {
        bytes: out.into_bytes(),
    })
}

fn read_skeleton(ws: &Workspace, targets: &[ReadTarget], args: &ArgMatches) -> Result<()> {
    ensure!(
        args.value_of("shell-range").is_none(),
        "--shell-range applies to a single file"
    );
    ensure!(
        args.value_of("after").is_none(),
        "--after applies to a single file"
    );
    let budget = if args.is_present("budget") {
        justless_core::cli_args::context_budget(ws, args)?
    } else {
        let settings = ws.settings()?;
        settings.max_output_bytes.max(settings.context_budget)
    };
    let filter = args.value_of("match").unwrap_or("");
    let kind = args.value_of("kind").unwrap_or("");
    let limit = if args.occurrences_of("limit") > 0 {
        Some(justless_core::cli_args::read_num(args, "limit", 1)?)
    } else {
        None
    };
    let max_depth = if args.is_present("depth") {
        Some(justless_core::cli_args::read_num(args, "depth", 1)?)
    } else {
        None
    };
    let json_mode = args.is_present("json");
    let fresh = args.is_present("fresh");
    let mut memory = justless_state::seen::Memory::open(ws, args.value_of("session"), fresh);
    let can_dedup = !json_mode
        && filter.is_empty()
        && kind.is_empty()
        && args.occurrences_of("limit") == 0
        && args.occurrences_of("budget") == 0;
    let opts = SkeletonOptions {
        budget,
        filter,
        kind,
        limit,
        max_depth,
        json_mode,
        fresh,
        can_dedup,
    };
    let output = build_skeleton_output(ws, targets, &opts, memory.as_mut())?;
    io::stdout().lock().write_all(&output.bytes)?;
    if let Some(mem) = memory {
        mem.save(ws);
    }
    Ok(())
}

struct PreparedExpand {
    file: String,
    source: Snapshot,
    digest: String,
    selector: String,
    multi: bool,
    spans: Vec<CoalescedSpan>,
}

impl PreparedExpand {
    /// Records every span as seen, in the session and in history, charging the
    /// `shown` bytes to the first.
    fn record(
        &self,
        ws: &Workspace,
        memory: &mut Option<justless_state::seen::Memory>,
        shown: u64,
    ) {
        for (index, span) in self.spans.iter().enumerate() {
            if let Some(mem) = memory.as_mut()
                && self.source.is_full_lines(&span.span)
            {
                mem.record_range(
                    &self.file,
                    &self.source.revision,
                    &self.source.text,
                    span.first,
                    span.last,
                );
            }
            let charged = if index == 0 { shown } else { 0 };
            justless_state::history::saw_expand(
                ws,
                &self.file,
                span.first,
                span.last,
                self.digest.clone(),
                charged,
            );
        }
    }

    /// What the session already saw of `span`: an unchanged notice or the lines
    /// changed since, with the command that prints it whole by `selector`.
    fn seen(
        &self,
        ws: &Workspace,
        mem: &mut justless_state::seen::Memory,
        span: &CoalescedSpan,
        selector: &str,
        fresh: bool,
    ) -> Option<String> {
        let full_hint = format!(
            "full: {} expand {} {} --fresh",
            ws.invocation().files,
            justless_core::workspace::shell_text(&self.file),
            justless_core::workspace::shell_text(selector)
        );
        mem.show_range(
            &self.file,
            &self.source.revision,
            &self.source.text,
            span.first,
            span.last,
            &self.source.text[span.span.clone()],
            fresh,
            &full_hint,
        )
    }
}

fn prepare_expand(
    ws: &Workspace,
    raw_file: &str,
    selector: &str,
    explicit_revision: Option<&str>,
    root_given: bool,
) -> Result<PreparedExpand> {
    let file = workspace_file(ws, raw_file, root_given)?;
    reject_reserved_path(&file, true)?;
    let mut source = Snapshot::open(ws, &file)?;
    if needs_outline(selector) {
        source.index(&file)?;
    }
    let parts = split_expand_selectors(&source, selector);
    let digest = justless_state::capture::source_digest(source.text.as_bytes());
    let multi = parts.len() > 1;
    let spans = if !multi {
        let resolved = source.resolve_span(parts[0], explicit_revision, 0)?;
        let label = match &resolved.id_label {
            Some(id) => format!("{id} L{}-{}", resolved.first, resolved.last),
            None => format!("L{}-{}", resolved.first, resolved.last),
        };
        vec![CoalescedSpan {
            span: resolved.span,
            first: resolved.first,
            last: resolved.last,
            anchor: resolved.anchor,
            label,
        }]
    } else {
        // Inherit an embedded revision from the first selector so callers can
        // write `REV#10,#11,#20` without repeating the 24-hex revision.
        let inherited = split_selector(parts[0]).0;
        let mut resolved = Vec::with_capacity(parts.len());
        for (order, part) in parts.into_iter().enumerate() {
            let rev = explicit_revision.or_else(|| split_selector(part).0.or(inherited));
            resolved.push(source.resolve_span(part, rev, order)?);
        }
        source.coalesce_spans(resolved)
    };
    Ok(PreparedExpand {
        file,
        source,
        digest,
        selector: selector.to_owned(),
        multi,
        spans,
    })
}

fn expand_json_value(prepared: &PreparedExpand) -> serde_json::Value {
    if !prepared.multi {
        let span = &prepared.spans[0];
        serde_json::json!({
            "file": prepared.file,
            "revision": prepared.source.revision,
            "selector": span.anchor,
            "first": span.first,
            "last": span.last,
            "content": &prepared.source.text[span.span.clone()],
        })
    } else {
        let spans: Vec<_> = prepared
            .spans
            .iter()
            .map(|span| {
                serde_json::json!({
                    "selector": span.anchor,
                    "first": span.first,
                    "last": span.last,
                    "content": &prepared.source.text[span.span.clone()],
                })
            })
            .collect();
        serde_json::json!({
            "file": prepared.file,
            "revision": prepared.source.revision,
            "spans": spans,
        })
    }
}

fn run_expand(ws: &Workspace, raw: &[&str], args: &ArgMatches, root_given: bool) -> Result<()> {
    let (targets, is_batch) = parse_expand_targets(ws, raw, root_given)?;
    let explicit_revision = args.value_of("revision");
    if is_batch {
        ensure!(
            explicit_revision.is_none(),
            "--revision applies to a single file; embed REV#... in each FILE:SELECTOR"
        );
    }
    // Resolve and verify every file and revision strictly before printing anything.
    let mut prepared = Vec::with_capacity(targets.len());
    for (raw_file, selector) in targets {
        prepared.push(prepare_expand(
            ws,
            raw_file,
            selector,
            explicit_revision,
            root_given,
        )?);
    }
    let json_mode = args.is_present("json");
    let fresh = args.is_present("fresh");
    let mut memory = justless_state::seen::Memory::open(ws, args.value_of("session"), fresh);

    if json_mode {
        if is_batch {
            let files: Vec<_> = prepared.iter().map(expand_json_value).collect();
            let encoded = serde_json::to_vec(&serde_json::json!({ "files": files }))?;
            io::stdout().lock().write_all(&encoded)?;
            for item in &prepared {
                let item_bytes = serde_json::to_vec(&expand_json_value(item))?.len() as u64;
                item.record(ws, &mut memory, item_bytes);
            }
        } else {
            let item = &prepared[0];
            let encoded = serde_json::to_vec(&expand_json_value(item))?;
            io::stdout().lock().write_all(&encoded)?;
            item.record(ws, &mut memory, encoded.len() as u64);
        }
        if let Some(mem) = memory {
            mem.save(ws);
        }
        return Ok(());
    }

    if !is_batch && !prepared[0].multi {
        // Single-selector `expand FILE SEL`: 100% raw exact source bytes (zero headers)
        // unless `--session` returns an unchanged notice or line-level delta.
        let item = &prepared[0];
        let span = &item.spans[0];
        let content = &item.source.text[span.span.clone()];
        if let Some(mem) = memory.as_mut()
            && item.source.is_full_lines(&span.span)
            && let Some(short) = item.seen(ws, mem, span, &item.selector, fresh)
        {
            io::stdout().lock().write_all(short.as_bytes())?;
            if let Some(mem) = memory {
                mem.save(ws);
            }
            return Ok(());
        }
        io::stdout().lock().write_all(content.as_bytes())?;
        justless_state::history::saw_expand(
            ws,
            &item.file,
            span.first,
            span.last,
            item.digest.clone(),
            content.len() as u64,
        );
        if let Some(mem) = memory {
            mem.save(ws);
        }
        return Ok(());
    }

    let mut out = String::new();
    let mut history_records: Vec<(String, usize, usize, String, u64)> = Vec::new();
    for item in &prepared {
        if is_batch {
            out.push_str("=== ");
            out.push_str(&item.file);
            out.push_str(" ===\n");
        }
        let item_start = out.len();
        let mut printed_whole = Vec::new();
        for span in &item.spans {
            let content = &item.source.text[span.span.clone()];
            let deduped = if let Some(mem) = memory.as_mut()
                && item.source.is_full_lines(&span.span)
            {
                let hint_sel = if item.multi {
                    span.anchor.as_str()
                } else {
                    item.selector.as_str()
                };
                item.seen(ws, mem, span, hint_sel, fresh)
            } else {
                None
            };
            if let Some(short) = deduped {
                out.push_str(&short);
                continue;
            }
            if item.multi {
                out.push_str("--- ");
                out.push_str(&span.label);
                out.push_str(" ---\n");
            }
            out.push_str(content);
            if !content.ends_with('\n') {
                out.push('\n');
            }
            printed_whole.push((span.first, span.last));
        }
        let item_bytes = (out.len() - item_start) as u64;
        for (index, (first, last)) in printed_whole.into_iter().enumerate() {
            let charged = if index == 0 { item_bytes } else { 0 };
            history_records.push((item.file.clone(), first, last, item.digest.clone(), charged));
        }
    }
    io::stdout().lock().write_all(out.as_bytes())?;
    for (file, first, last, digest, charged) in history_records {
        justless_state::history::saw_expand(ws, &file, first, last, digest, charged);
    }
    if let Some(mem) = memory {
        mem.save(ws);
    }
    Ok(())
}

pub fn run(ws: &Workspace, name: &str, args: &ArgMatches, root_given: bool) -> Result<()> {
    if name == "expand" {
        let raw: Vec<&str> = args.values_of("file").unwrap().collect();
        return run_expand(ws, &raw, args, root_given);
    }
    let resolved_single_file = if name == "read" {
        let raw_paths: Vec<&str> = args.values_of("file").unwrap().collect();
        let targets: Vec<ReadTarget> = raw_paths
            .iter()
            .map(|raw| resolve_read_target(ws, raw, root_given))
            .collect::<Result<_>>()?;
        if targets.iter().any(|t| matches!(t, ReadTarget::Dir { .. })) {
            return read_skeleton(ws, &targets, args);
        }
        let files: Vec<String> = targets
            .into_iter()
            .map(|t| match t {
                ReadTarget::File(file) => file,
                ReadTarget::Dir { .. } => unreachable!(),
            })
            .collect();
        if files.len() > 1 {
            return read_many_resolved(ws, &files, args);
        }
        files.into_iter().next().unwrap()
    } else {
        let argument = args.value_of("file").unwrap();
        let file = workspace_file(ws, argument, root_given)?;
        reject_reserved_path(&file, false)?;
        file
    };
    let file = resolved_single_file.as_str();
    let mut source = Snapshot::open(ws, file)?;
    if name == "read" {
        let budget = justless_core::cli_args::context_budget(ws, args)?;
        let outline = ["outline", "json", "match", "kind", "after", "limit"]
            .iter()
            .any(|id| args.occurrences_of(id) > 0);
        let digest = justless_state::capture::source_digest(source.text.as_bytes());
        let fresh = args.is_present("fresh");
        let mut memory = justless_state::seen::Memory::open(ws, args.value_of("session"), fresh);
        if !outline && source.text.len() <= budget {
            if let Some(mem) = memory.as_mut()
                && !source.text.is_empty()
            {
                let full_hint = format!(
                    "full: {} read {} --fresh",
                    ws.invocation().files,
                    justless_core::workspace::shell_text(file)
                );
                if let Some(short) = mem.show_range(
                    file,
                    &source.revision,
                    &source.text,
                    1,
                    source.line_count(),
                    &source.text,
                    fresh,
                    &full_hint,
                ) {
                    io::stdout().lock().write_all(short.as_bytes())?;
                    if let Some(mem) = memory {
                        mem.save(ws);
                    }
                    return Ok(());
                }
            }
            io::stdout().lock().write_all(source.text.as_bytes())?;
            // The whole file, recorded as `expand FILE L1-N` would record it.
            let lines = source.text.lines().count();
            if lines > 0 {
                justless_state::history::saw_expand(
                    ws,
                    file,
                    1,
                    lines,
                    digest,
                    source.text.len() as u64,
                );
            }
            if let Some(mem) = memory {
                mem.save(ws);
            }
            return Ok(());
        }
        source.index(file)?;
        let page = source.page_filtered(
            args.value_of("match").unwrap_or(""),
            args.value_of("kind").unwrap_or(""),
            args.value_of("after"),
            justless_core::cli_args::read_num(args, "limit", 1)?,
            budget,
        )?;
        let can_dedup_outline = !args.is_present("json")
            && args.value_of("match").is_none()
            && args.value_of("kind").is_none()
            && args.value_of("after").is_none()
            && args.occurrences_of("limit") == 0
            && args.occurrences_of("budget") == 0;
        if args.is_present("json") {
            let encoded = serde_json::to_vec(&page)?;
            io::stdout().lock().write_all(&encoded)?;
            justless_state::history::saw_outline_measured(
                ws,
                file,
                digest,
                source.text.len() as u64,
                encoded.len() as u64,
            );
        } else {
            let rendered = page.display();
            if can_dedup_outline && let Some(mem) = memory.as_mut() {
                let full_hint = format!(
                    "full outline: {} read {} --outline --fresh",
                    ws.invocation().files,
                    justless_core::workspace::shell_text(file)
                );
                if let Some(notice) =
                    mem.saw_outline(file, &source.revision, &rendered, fresh, &full_hint)
                {
                    print!("{notice}");
                    if let Some(mem) = memory {
                        mem.save(ws);
                    }
                    return Ok(());
                }
            }
            print!("{rendered}");
            justless_state::history::saw_outline_measured(
                ws,
                file,
                digest,
                source.text.len() as u64,
                rendered.len() as u64,
            );
        }
        if let Some(mem) = memory {
            mem.save(ws);
        }
    } else {
        return edit(ws, file, source, args);
    }
    Ok(())
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Replace,
    Before,
    After,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    selector: String,
    replacement: String,
    #[serde(default)]
    mode: Mode,
}

fn edit(ws: &Workspace, file: &str, mut source: Snapshot, args: &ArgMatches) -> Result<()> {
    reject_reserved_path(file, false)?;
    let mut input = String::new();
    match args.value_of("replacement-file") {
        Some(path) => {
            input = fs::read_to_string(path)
                .with_context(|| format!("read replacement file {path}"))?;
        }
        None => {
            io::stdin().read_to_string(&mut input)?;
        }
    }
    let is_batch = args.is_present("batch");
    let edits: Vec<Edit> = if is_batch {
        serde_json::from_str(&input).context("parse --batch JSON array of edits")?
    } else {
        vec![Edit {
            selector: args.value_of("selector").unwrap().into(),
            replacement: input,
            mode: if args.is_present("before") {
                Mode::Before
            } else if args.is_present("after") {
                Mode::After
            } else {
                Mode::Replace
            },
        }]
    };
    ensure!(!edits.is_empty(), "empty batch");
    if edits.iter().any(|edit| needs_outline(&edit.selector)) {
        source.index(file)?;
    }
    let mut resolved = Vec::new();
    for (idx, edit) in edits.into_iter().enumerate() {
        let span = source
            .resolve(&edit.selector, args.value_of("revision"), true)
            .map_err(|err| {
                if is_batch {
                    anyhow::anyhow!("batch edit #{} (`{}`): {err}", idx + 1, edit.selector)
                } else {
                    err
                }
            })?;
        let span = match edit.mode {
            Mode::Replace => span,
            Mode::Before => {
                let at = source.line_aligned_start(span.start);
                at..at
            }
            Mode::After => {
                let at = source.line_aligned_end(span.end);
                at..at
            }
        };
        ensure!(!edit.replacement.contains('\0'), "replacement must be text");
        resolved.push((span, edit.replacement, edit.mode, edit.selector));
    }
    resolved.sort_by_key(|(range, _, mode, _)| {
        let mode_rank: u8 = match mode {
            Mode::After => 0,
            Mode::Before => 1,
            Mode::Replace => 2,
        };
        (range.start, range.end, mode_rank)
    });
    for pair in resolved.windows(2) {
        let (a_range, _, a_mode, a_sel) = &pair[0];
        let (b_range, _, b_mode, b_sel) = &pair[1];
        let allowed_after_before_replace = a_range.is_empty()
            && matches!(a_mode, Mode::After)
            && matches!(b_mode, Mode::Replace)
            && !b_range.is_empty()
            && a_range.start == b_range.start;
        let disjoint = a_range.end <= b_range.start
            && (a_range.start != b_range.start || allowed_after_before_replace);
        if !disjoint {
            let fmt_loc = |sel: &str, mode: Mode, range: &std::ops::Range<usize>| {
                let first = source.line(range.start);
                let last = source.line(range.end.saturating_sub(1).max(range.start));
                let lines = if first == last {
                    format!("L{first}")
                } else {
                    format!("L{first}-{last}")
                };
                match mode {
                    Mode::Replace => format!("`{sel}` {lines}"),
                    Mode::Before => format!("`{sel}` (before, {lines})"),
                    Mode::After => format!("`{sel}` (after, {lines})"),
                }
            };
            bail!(
                "overlapping edits ({} and {}); batch rejected",
                fmt_loc(a_sel, *a_mode, a_range),
                fmt_loc(b_sel, *b_mode, b_range),
            );
        }
    }
    // Replacements are written verbatim, line endings included: an edit only
    // touches its own span and writes exactly the bytes it was given.
    // A last line without a newline ends the file, so text inserted after it
    // starts a line of its own, in the file's line ending, rather than joining
    // it, unless the text already starts with a line ending.
    let eol = match source.text.rfind('\n') {
        Some(i) if source.text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    };
    let mut edited = String::new();
    let mut offset = 0;
    for (range, replacement, mode, _) in &mut resolved {
        edited.push_str(&source.text[offset..range.start]);
        if matches!(mode, Mode::After)
            && range.start == source.text.len()
            && !replacement.is_empty()
            && !replacement.starts_with(['\n', '\r'])
            && !edited.is_empty()
            && !edited.ends_with('\n')
        {
            replacement.insert_str(0, eol);
        }
        edited.push_str(replacement);
        offset = range.end;
    }
    edited.push_str(&source.text[offset..]);
    ensure!(
        edited.len() as u64 <= ws.settings()?.max_file_bytes,
        "result exceeds max_file_bytes"
    );
    let mut shift = 0isize;
    let changes: Vec<Change> = resolved
        .iter()
        .map(|(range, replacement, _, _)| {
            let start = range.start.saturating_add_signed(shift);
            shift += replacement.len() as isize - range.len() as isize;
            Change {
                before: range.clone(),
                after: start..start + replacement.len(),
            }
        })
        .collect();
    let verdict = if edited == source.text {
        None
    } else {
        syntax_check::judge(&ws.root, file, Some(&source.text), &edited, &changes, true)
    };
    // Only a certain problem in a file that parsed blocks the edit. Others are
    // reported on stderr after it is written.
    let rejected = matches!(verdict, Some(Verdict::Introduced { certain: true, .. }))
        && !args.is_present("allow-parse-errors");
    let dry_run = args.is_present("dry-run");
    if rejected && !dry_run {
        bail!(rejection(ws, file, &edited, &changes, verdict.as_ref()));
    }
    ws.prepare_state()?;
    let _lock = lock_state(&ws.state.join("edit.lock"))?;
    let path = ws.source_path(file)?;
    let check_unchanged = |target_path: &Path| -> Result<()> {
        let on_disk = justless_core::text::read_regular(target_path)?;
        ensure!(
            on_disk == source.text.as_bytes(),
            "stale revision for {file}: file changed on disk during edit (current is {}); run `{} read {} --outline` before retrying",
            revision_for(file, &on_disk),
            ws.invocation().files,
            justless_core::workspace::shell_text(file)
        );
        Ok(())
    };
    if dry_run {
        check_unchanged(&path)?;
        preview(file, &path, &source.text, &edited)?;
        if rejected {
            bail!(rejection(ws, file, &edited, &changes, verdict.as_ref()));
        }
        report(file, &source.text, &edited, verdict.as_ref());
        return Ok(());
    }
    // Opening for writing applies the same permission check as a shell write.
    let mut target = justless_core::text::open_regular_write_nofollow(&path)
        .with_context(|| format!("{file} is not writable"))?;
    let replacement = path
        .parent()
        .and_then(|dir| NamedTempFile::new_in(dir).ok())
        .filter(|temp| replaceable(&path, temp));
    let unchanged = || -> Result<()> { check_unchanged(&ws.source_path(file)?) };
    match replacement {
        Some(mut temp) if edited != source.text => {
            temp.write_all(edited.as_bytes())?;
            temp.as_file()
                .set_permissions(target.metadata()?.permissions())?;
            temp.as_file().sync_all()?;
            unchanged()?;
            // A bind-mounted file, for one, cannot be renamed over. On
            // Windows, holding `target` open would block replacing `path` with
            // `ERROR_SHARING_VIOLATION`, so drop it before persisting and
            // reopen only on fallback.
            #[cfg(windows)]
            {
                drop(target);
                if temp.persist(&path).is_err() {
                    let mut target = justless_core::text::open_regular_write_nofollow(&path)
                        .with_context(|| format!("{file} is not writable"))?;
                    write_in_place_with_rollback(
                        &mut target,
                        edited.as_bytes(),
                        source.text.as_bytes(),
                    )?;
                }
            }
            #[cfg(not(windows))]
            {
                if temp.persist(&path).is_err() {
                    write_in_place_with_rollback(
                        &mut target,
                        edited.as_bytes(),
                        source.text.as_bytes(),
                    )?;
                }
            }
        }
        _ => {
            unchanged()?;
            if edited != source.text {
                write_in_place_with_rollback(
                    &mut target,
                    edited.as_bytes(),
                    source.text.as_bytes(),
                )?;
            }
        }
    }
    println!(
        "{} edits · revision {}",
        resolved.len(),
        revision_for(file, edited.as_bytes())
    );
    report(file, &source.text, &edited, verdict.as_ref());
    Ok(())
}

/// Why an edit that leaves the file unparseable was rejected: the parser's
/// location and message, a few lines around it, the lines the edit wrote and
/// the flag that writes it anyway. Secrets in the quoted lines are masked.
fn rejection(
    ws: &Workspace,
    file: &str,
    edited: &str,
    changes: &[Change],
    verdict: Option<&Verdict>,
) -> String {
    format_rejection(ws, file, edited, changes, verdict, false)
}

fn format_rejection(
    ws: &Workspace,
    file: &str,
    edited: &str,
    changes: &[Change],
    verdict: Option<&Verdict>,
    is_rename: bool,
) -> String {
    let Some(Verdict::Introduced {
        problem,
        unbalanced,
        ..
    }) = verdict
    else {
        return if is_rename {
            "rename rejected with 0 files modified".into()
        } else {
            "edit rejected".into()
        };
    };
    let mut out = if is_rename {
        format!(
            "rename aborted with 0 files modified: it leaves {file} unparseable\n{}\n",
            syntax_check::located(file, edited, problem)
        )
    } else {
        format!(
            "edit rejected: it leaves {file} unparseable, and the file is unchanged\n{}\n",
            syntax_check::located(file, edited, problem)
        )
    };
    let (line, column) = syntax_check::line_column(edited, problem.bytes.start);
    let mut lines: Vec<&str> = edited.split('\n').collect();
    // The empty piece after a final newline is no line, unless the error is there.
    if lines.len() > line && lines.last() == Some(&"") {
        lines.pop();
    }
    let first = line.saturating_sub(2).max(1);
    let last = (line + 2).min(lines.len());
    let width = last.to_string().len();
    for number in first..=last {
        let text = lines[number - 1].trim_end_matches('\r');
        let text = clipped(text, 160);
        out.push_str(&format!("{number:>width$} | {text}\n"));
        if number == line {
            // Keep tabs so the caret lines up under the column.
            let pad: String = text
                .chars()
                .take(column - 1)
                .map(|c| if c == '\t' { '\t' } else { ' ' })
                .collect();
            out.push_str(&format!("{:>width$} | {pad}^\n", ""));
        }
    }
    let mut written: Vec<String> = changes
        .iter()
        .map(|change| {
            let start = syntax_check::line_column(edited, change.after.start).0;
            let end = syntax_check::line_column(edited, change.after.end.saturating_sub(1))
                .0
                .max(start);
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect();
    written.dedup();
    let more = written.len().saturating_sub(4);
    written.truncate(4);
    let mut lines = written.join(", ");
    if more > 0 {
        lines.push_str(&format!(" and {more} more"));
    }
    let plural = if lines.contains(['-', ',', ' ']) {
        "s"
    } else {
        ""
    };
    let unbalanced_note = if *unbalanced {
        ", and its brackets no longer pair up"
    } else {
        ""
    };
    if is_rename {
        out.push_str(&format!(
            "The rename updated line{plural} {lines}. The file parsed before it{unbalanced_note}. Choose a different target name or update the affected file manually."
        ));
    } else {
        out.push_str(&format!(
            "The edit wrote line{plural} {lines}. The file parsed before it{unbalanced_note}. Fix the replacement, or pass --allow-parse-errors to write it anyway."
        ));
    }
    match justless_core::redact::for_workspace(ws) {
        Some(redactor) => redactor.text(&out).into_owned(),
        None => out,
    }
}

/// Tells stderr how an edit changed a file's parse state when there is news: it
/// broke the file, or the file did not parse before the edit.
fn report(file: &str, before: &str, after: &str, verdict: Option<&Verdict>) {
    let at = |text: &str, problem: &syntax_check::Problem| {
        let (line, column) = syntax_check::line_column(text, problem.bytes.start);
        format!("{line}:{column}")
    };
    let message = match verdict {
        Some(Verdict::Introduced {
            problem,
            parsed_before: true,
            certain: true,
            ..
        }) => format!(
            "{file} no longer parses: {}",
            syntax_check::located(file, after, problem)
        ),
        Some(Verdict::Introduced {
            problem,
            parsed_before: true,
            ..
        }) => format!(
            "warning: {file} may no longer parse: {}. The edit was written, because this parser may not know newer syntax or the file's macros. Check the lines it wrote.",
            syntax_check::located(file, after, problem)
        ),
        Some(Verdict::Introduced { problem, .. }) => format!(
            "{file} did not parse before this edit and now also fails in the text it wrote: {}",
            syntax_check::located(file, after, problem)
        ),
        Some(Verdict::Fixed { was }) => format!(
            "{file} parses after this edit; before it, it failed at {}",
            at(before, was)
        ),
        Some(Verdict::Unchanged { problem }) => format!(
            "{file} did not parse before this edit and still fails where it did: {}",
            syntax_check::located(file, after, problem)
        ),
        Some(Verdict::Moved { was, now }) => format!(
            "{file} did not parse before this edit (it failed at {}) and now fails at {}",
            at(before, was),
            syntax_check::located(file, after, now)
        ),
        Some(Verdict::GaveUp) => {
            format!("warning: {file} was not parse-checked, because parsing it took too long")
        }
        Some(Verdict::Clean) | None => return,
    };
    eprintln!("justless: {message}");
}

/// Whether renaming `temp` over `path` keeps the file's hard links, owner,
/// group and extended attributes. Otherwise the edit is written in place.
#[cfg(unix)]
fn replaceable(path: &Path, temp: &NamedTempFile) -> bool {
    use std::os::unix::fs::{MetadataExt, fchown};
    let Ok(old) = fs::metadata(path) else {
        return false;
    };
    // Only root can keep another owner, but a member can keep the group.
    if fchown(temp.as_file(), Some(old.uid()), Some(old.gid())).is_err() {
        let _ = fchown(temp.as_file(), None, Some(old.gid()));
    }
    let Ok(new) = temp.as_file().metadata() else {
        return false;
    };
    old.nlink() == 1
        && (old.uid(), old.gid()) == (new.uid(), new.gid())
        && keeps_attributes(path, temp.path())
}

#[cfg(not(unix))]
fn replaceable(_: &Path, _: &NamedTempFile) -> bool {
    true
}

/// Whether the new file already has every extended attribute name the old
/// one has, such as those the system adds to every new file.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn keeps_attributes(old: &Path, new: &Path) -> bool {
    let names = |path: &Path| {
        let mut list = vec![0; rustix::fs::listxattr_query(path).unwrap_or(0)];
        let len = rustix::fs::listxattr(path, &mut list[..]).unwrap_or(0);
        list.truncate(len);
        list.split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>()
    };
    let kept = names(new);
    names(old).iter().all(|name| kept.contains(name))
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
fn keeps_attributes(_: &Path, _: &Path) -> bool {
    true
}

/// Overwrites the file's bytes, keeping its inode and metadata, at the cost
/// of the atomic rename.
fn write_in_place(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

/// Overwrites the file in place, attempting a best-effort rollback to `original`
/// if writing the new bytes fails partway through.
fn write_in_place_with_rollback(file: &mut File, bytes: &[u8], original: &[u8]) -> io::Result<()> {
    if let Err(err) = write_in_place(file, bytes) {
        let _ = write_in_place(file, original);
        return Err(err);
    }
    Ok(())
}

/// Prints the edit as a Git patch whose headers name the workspace-relative
/// file, so `git apply` can apply it from the workspace root.
fn preview(file: &str, path: &Path, before: &str, after: &str) -> Result<()> {
    let sides = tempfile::tempdir()?;
    let permissions = fs::metadata(path)?.permissions();
    for (side, text) in [("a", before), ("b", after)] {
        let copy = sides.path().join(side).join(file);
        fs::create_dir_all(copy.parent().context("expected source directory")?)?;
        fs::write(&copy, text)?;
        fs::set_permissions(&copy, permissions.clone())?;
    }
    let result = Command::new("git")
        .current_dir(sides.path())
        .args([
            "diff",
            "--no-index",
            "--no-prefix",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--",
        ])
        .arg(Path::new("a").join(file))
        .arg(Path::new("b").join(file))
        .output()
        .context("run git diff")?;
    ensure!(
        matches!(result.status.code(), Some(0 | 1)),
        "git diff failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(io::stdout().lock().write_all(&result.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_selector_and_entry_range_parse_inclusive_ranges() {
        assert_eq!(entry_range("1..#12"), Some((1, 12)));
        assert_eq!(entry_range("3..7"), Some((3, 7)));
        assert_eq!(entry_range("12"), None);
        assert_eq!(entry_range("a..#b"), None);

        assert_eq!(split_selector("#1..#12"), (None, "1..#12"));
        assert_eq!(split_selector("#1..12"), (None, "1..12"));
        let rev = "0123456789abcdef01234567";
        let full = format!("{rev}#1..#12");
        assert_eq!(split_selector(&full), (Some(rev), "1..#12"));
        assert_eq!(split_selector("#5"), (None, "5"));
    }

    #[test]
    fn entry_range_resolution_and_validation() {
        let text = concat!(
            "use std::fs;\n",
            "use std::io;\n",
            "use std::path::Path;\n",
            "use std::fmt;\n\n",
            "pub fn alpha() -> usize { 1 }\n",
            "pub fn beta() -> usize { 2 }\n",
        );
        let mut snap = Snapshot::from_text("src/lib.rs", text.to_owned());
        snap.index("src/lib.rs").unwrap();
        let rev = snap.revision.clone();

        let imports = snap.resolve(&format!("{rev}#1..#4"), None, false).unwrap();
        assert_eq!(
            &snap.text[imports],
            "use std::fs;\nuse std::io;\nuse std::path::Path;\nuse std::fmt;"
        );

        let single = snap.resolve("#5..#5", None, false).unwrap();
        assert_eq!(&snap.text[single], "pub fn alpha() -> usize { 1 }");

        assert!(snap.resolve("#0..#2", None, false).is_err());
        assert!(snap.resolve("#4..#2", None, false).is_err());
        assert!(snap.resolve("#1..#99", None, false).is_err());
        assert!(
            snap.resolve("000000000000000000000000#1..#4", None, false)
                .is_err()
        );
    }

    #[test]
    fn coalesce_spans_merges_containment_and_overlaps() {
        let text = concat!(
            "mod outer {\n",
            "    pub fn inside() -> usize {\n",
            "        1\n",
            "    }\n",
            "}\n",
            "pub fn after() -> usize {\n",
            "    2\n",
            "}\n",
        );
        let mut snap = Snapshot::from_text("src/lib.rs", text.to_owned());
        snap.index("src/lib.rs").unwrap();
        let rev = snap.revision.clone();

        // Parent `#1` (mod outer) contains `#2` (outer::inside).
        let r1 = snap.resolve_span(&format!("{rev}#1"), None, 0).unwrap();
        let r2 = snap.resolve_span("#2", Some(&rev), 1).unwrap();
        let merged = snap.coalesce_spans(vec![r1, r2]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].label, "#1 L1-5 (includes #2)");
        assert_eq!(
            &snap.text[merged[0].span.clone()],
            "mod outer {\n    pub fn inside() -> usize {\n        1\n    }\n}"
        );

        // Overlapping line ranges `L1-4,L3-7` merge into `L1-7`.
        let l1 = snap.resolve_span("L1-4", None, 0).unwrap();
        let l2 = snap.resolve_span("L3-7", None, 1).unwrap();
        let merged_lines = snap.coalesce_spans(vec![l1, l2]);
        assert_eq!(merged_lines.len(), 1);
        assert_eq!(merged_lines[0].label, "L1-7");
        assert_eq!(merged_lines[0].first, 1);
        assert_eq!(merged_lines[0].last, 7);
    }

    #[test]
    fn windows_drive_prefix_detection_avoids_splitting_drive_colon() {
        assert!(has_windows_drive_prefix(r"C:\repo\src\lib.rs:L1-10"));
        assert!(has_windows_drive_prefix("D:/repo/src/lib.rs:Foo::bar"));
        assert!(!has_windows_drive_prefix("a:L1-10"));
        assert!(!has_windows_drive_prefix("src/lib.rs:L1-10"));
    }

    #[test]
    fn outline_folds_five_plus_single_line_constants_and_slims_plain_rust_types() {
        let mut text = String::new();
        for i in 1..=6 {
            text.push_str(&format!("const K_{i}: usize = {i};\n"));
        }
        text.push_str("struct Local {\n    x: usize,\n}\n");
        text.push_str("pub struct Exported {\n    pub x: usize,\n}\n");
        let mut snap = Snapshot::from_text("src/cfg.rs", text);
        snap.index("src/cfg.rs").unwrap();

        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(page.contains("#1..#6 L1-6 constants (6 items)\n"), "{page}");
        assert!(page.contains("#7 L7-9 struct Local\n"), "{page}");
        assert!(
            page.contains("#8 L10-12 struct Exported  pub struct Exported\n"),
            "{page}"
        );

        // `--match` bypasses folding and still finds individual constants and slimmed structs.
        let matched = snap.page("K_4", None, 40, 4096).unwrap().display();
        assert!(matched.contains("#4 L4-4 constant K_4"), "{matched}");
        assert!(!matched.contains("constants ("), "{matched}");

        let matched_struct = snap.page("struct Local", None, 40, 4096).unwrap().display();
        assert!(
            matched_struct.contains("#7 L7-9 struct Local\n"),
            "{matched_struct}"
        );
    }

    #[test]
    fn markdown_outline_eliminates_heading_duplication_on_docs_reference() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference.md");
        let text = fs::read_to_string(&path).unwrap();
        let mut snap = Snapshot::from_text("docs/reference.md", text.clone());
        snap.index("docs/reference.md").unwrap();

        // Compute the legacy redundant heading-only outline bytes for apples-to-apples comparison.
        let lines: Vec<&str> = text.lines().collect();
        let legacy_sections = justless_core::markdown::sections(&lines);
        let mut legacy_heading_bytes = 0usize;
        let mut legacy_page1_rows = 0usize;
        let mut legacy_page1_bytes =
            format!("revision {} · {} lines\n", snap.revision, snap.lines.len()).len();
        let reserve = 80;
        for (idx, sec) in legacy_sections.iter().enumerate() {
            let raw = lines[sec.heading.first..=sec.heading.last]
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let row = format!(
                "#{} L{}-{} heading {}  {}\n",
                idx + 1,
                sec.heading.first + 1,
                sec.end,
                clipped(&sec.heading.title, 100),
                clipped(&raw, 160)
            );
            legacy_heading_bytes += row.len();
            if legacy_page1_rows < 40 && legacy_page1_bytes + reserve + row.len() <= 2400 {
                legacy_page1_bytes += row.len();
                legacy_page1_rows += 1;
            }
        }

        let full_page = snap.page("", None, 500, 100_000).unwrap();
        let full_display = full_page.display();
        let new_heading_bytes: usize = full_page
            .entries
            .iter()
            .filter(|row| matches!(row.kind.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6"))
            .map(|row| {
                assert!(
                    row.signature.is_empty(),
                    "redundant signature on {}",
                    row.display()
                );
                row.display().len()
            })
            .sum();
        // Eliminating `heading ...  ## ...` cuts heading bytes by >40% (~45%).
        assert!(
            new_heading_bytes * 100 <= legacy_heading_bytes * 60,
            "expected >=40% heading byte reduction: before={legacy_heading_bytes}, after={new_heading_bytes}"
        );
        // Even with new table and code anchors included, the full outline is smaller than legacy headings alone.
        assert!(
            full_display.len() < legacy_heading_bytes,
            "expected full outline ({}) < legacy headings ({legacy_heading_bytes})",
            full_display.len()
        );
        assert!(!full_display.contains(" heading "), "{full_display}");

        // Default page 1 (limit=40, budget=2400) fits more entries in fewer bytes than legacy.
        let page1 = snap.page("", None, 40, 2400).unwrap();
        assert!(
            page1.entries.len() > legacy_page1_rows,
            "expected page 1 to fit more entries: new={} vs legacy={legacy_page1_rows}",
            page1.entries.len()
        );
        assert!(
            page1.display().len() < legacy_page1_bytes,
            "expected page 1 bytes ({}) < legacy ({legacy_page1_bytes})",
            page1.display().len()
        );

        // Verify real `table` and `code` anchors exist in `docs/reference.md` and expand cleanly.
        let rev = snap.revision.clone();
        let tables: Vec<_> = full_page
            .entries
            .iter()
            .filter(|row| row.kind == "table")
            .collect();
        let codes: Vec<_> = full_page
            .entries
            .iter()
            .filter(|row| row.kind == "code")
            .collect();
        assert!(
            !tables.is_empty(),
            "expected large tables in docs/reference.md"
        );
        assert!(
            !codes.is_empty(),
            "expected large fenced code blocks in docs/reference.md"
        );
        for row in tables {
            let span = snap
                .resolve(&format!("{rev}#{}", row.id), None, false)
                .unwrap();
            let expanded = &snap.text[span];
            assert!(expanded.trim_start().starts_with('|'), "{expanded}");
            assert!(row.signature.is_empty());
        }
        for row in codes {
            let span = snap
                .resolve(&format!("{rev}#{}", row.id), None, false)
                .unwrap();
            let expanded = &snap.text[span];
            let trimmed = expanded.trim_start();
            assert!(
                trimmed.starts_with("```") || trimmed.starts_with("~~~"),
                "{expanded}"
            );
            assert!(row.signature.is_empty());
        }
    }

    #[test]
    fn markdown_frontmatter_setext_code_and_table_anchors_expand_and_edit_exact_bytes() {
        let mut fence = String::from("```yaml title=\"pipeline\"\n");
        for i in 1..=13 {
            fence.push_str(&format!("step_{i}: run_{i}\n"));
        }
        fence.push_str("```\n");

        let mut table = String::from("| Flag | Effect |\n| --- | --- |\n");
        for i in 1..=8 {
            table.push_str(&format!("| --opt-{i} | sets {i} |\n"));
        }

        let frontmatter = "---\ntitle: Spec\ndescription: Exact bytes\ntags:\n  - md\n---\n";
        let setext = "Overview\n========\n\nIntro paragraph.\n\n";
        let section2 = "## Details\n\n";
        let doc = format!("{frontmatter}{setext}{section2}{fence}\n{table}");

        let mut snap = Snapshot::from_text("guide.md", doc.clone());
        snap.index("guide.md").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 4096).unwrap().display();

        assert!(
            page.contains("#1 L1-6 frontmatter keys: title, description, tags\n"),
            "{page}"
        );
        assert!(page.contains("#2 L7-39 h1 Overview\n"), "{page}");
        assert!(page.contains("#3 L12-39 h2 Details\n"), "{page}");
        assert!(page.contains("#4 L14-28 code yaml\n"), "{page}");
        assert!(
            page.contains("#5 L30-39 table Flag | Effect (8 rows)\n"),
            "{page}"
        );
        // Setext underline and redundant fence/table/heading headers must never leak.
        assert!(!page.contains("========"), "{page}");
        assert!(!page.contains("## Details  ##"), "{page}");
        assert!(!page.contains("```yaml"), "{page}");

        // `--match` still finds blocks via their raw header text.
        assert!(
            snap.page("Exact bytes", None, 40, 4096)
                .unwrap()
                .display()
                .contains("frontmatter")
        );
        assert!(
            snap.page("pipeline", None, 40, 4096)
                .unwrap()
                .display()
                .contains("code yaml")
        );
        assert!(
            snap.page("## Details", None, 40, 4096)
                .unwrap()
                .display()
                .contains("h2 Details")
        );
        assert!(
            snap.page("Effect", None, 40, 4096)
                .unwrap()
                .display()
                .contains("table Flag | Effect")
        );

        // Exact byte expand round-trips for frontmatter, code block, and table.
        let fm_span = snap.resolve(&format!("{rev}#1"), None, true).unwrap();
        assert_eq!(&snap.text[fm_span.clone()], frontmatter);
        let code_span = snap.resolve(&format!("{rev}#4"), None, true).unwrap();
        assert_eq!(&snap.text[code_span.clone()], fence);
        let table_span = snap.resolve(&format!("{rev}#5"), None, true).unwrap();
        assert_eq!(&snap.text[table_span.clone()], table);

        // Simulated verified edit on frontmatter and table anchors replaces exact bytes.
        let new_fm = "---\ntitle: Updated\n---\n";
        let edited_fm = format!("{}{new_fm}{}", &doc[..fm_span.start], &doc[fm_span.end..]);
        assert!(edited_fm.starts_with("---\ntitle: Updated\n---\nOverview\n========\n"));

        let new_table = "| Flag | Effect |\n| --- | --- |\n| --all | done |\n";
        let edited_table = format!(
            "{}{new_table}{}",
            &doc[..table_span.start],
            &doc[table_span.end..]
        );
        assert!(edited_table.ends_with(&format!("{fence}\n{new_table}")));
    }

    #[test]
    fn window_applies_slim_signature_to_markdown_and_rust() {
        // Markdown ranged window: headings, code, and table have no duplicate signatures.
        let mut md = String::new();
        for i in 1..=6 {
            md.push_str(&format!("## Section {i}\n\n"));
            for j in 1..=10 {
                md.push_str(&format!("Paragraph {i}.{j}.\n"));
            }
            md.push('\n');
        }
        let mut md_snap = Snapshot::from_text("doc.md", md);
        md_snap.index("doc.md").unwrap();
        let md_window = md_snap
            .window(1, 70)
            .expect("markdown window")
            .display(true);
        assert!(md_window.contains("#1 L1-13 h2 Section 1\n"), "{md_window}");
        assert!(
            md_window.contains("#2 L14-26 h2 Section 2\n"),
            "{md_window}"
        );
        assert!(!md_window.contains("  ## Section"), "{md_window}");

        // Rust ranged window: plain types slimmed, `pub` types keep their signature.
        let mut rs = String::new();
        for i in 1..=6 {
            rs.push_str(&format!("struct Local{i} {{\n"));
            for f in 1..=4 {
                rs.push_str(&format!("    f{f}: usize,\n"));
            }
            rs.push_str("}\n");
            rs.push_str(&format!("pub struct Exported{i} {{\n"));
            for f in 1..=4 {
                rs.push_str(&format!("    pub f{f}: usize,\n"));
            }
            rs.push_str("}\n");
        }
        let mut rs_snap = Snapshot::from_text("src/types.rs", rs);
        rs_snap.index("src/types.rs").unwrap();
        let rs_window = rs_snap.window(1, 70).expect("rust window").display(true);
        assert!(rs_window.contains("#1 L1-6 struct Local1\n"), "{rs_window}");
        assert!(
            rs_window.contains("#2 L7-12 struct Exported1  pub struct Exported1\n"),
            "{rs_window}"
        );
        assert!(!rs_window.contains("  struct Local1"), "{rs_window}");
    }

    #[test]
    fn window_folds_imports_modules_and_constants_with_exact_expand() {
        let mut src = String::new();
        for i in 1..=6 {
            src.push_str(&format!("use std::collections::Type{i};\n"));
        }
        src.push('\n');
        for i in 1..=4 {
            src.push_str(&format!("mod part_{i};\n"));
        }
        src.push('\n');
        for i in 1..=6 {
            src.push_str(&format!("const LIMIT_{i}: usize = {i};\n"));
        }
        src.push('\n');
        for i in 1..=6 {
            src.push_str(&format!(
                "pub fn worker_{i}(v: usize) -> usize {{\n    let a = v + {i};\n    a * 2\n}}\n\n"
            ));
        }

        let mut snap = Snapshot::from_text("src/lib.rs", src);
        snap.index("src/lib.rs").unwrap();
        let rev = snap.revision.clone();
        let win = snap.window(1, 50).expect("window should succeed");
        let with_sigs = win.display(true);
        let without_sigs = win.display(false);

        for rendered in [&with_sigs, &without_sigs] {
            assert!(
                rendered.contains("#1..#6 L1-6 imports (6 items)\n"),
                "{rendered}"
            );
            assert!(
                rendered.contains("#7..#10 L8-11 modules (4 items)\n"),
                "{rendered}"
            );
            assert!(
                rendered.contains("#11..#16 L13-18 constants (6 items)\n"),
                "{rendered}"
            );
            assert!(!rendered.contains("#2 L2-2"), "{rendered}");
            assert!(!rendered.contains("#12 L14-14"), "{rendered}");
        }
        assert!(
            with_sigs
                .contains("#17 L20-23 function worker_1  pub fn worker_1(v: usize) -> usize\n"),
            "{with_sigs}"
        );
        assert!(
            without_sigs.contains("#17 L20-23 function worker_1\n"),
            "{without_sigs}"
        );

        // `#A..#B` from the folded window resolves exact source bytes.
        let import_span = snap.resolve(&format!("{rev}#1..#6"), None, true).unwrap();
        assert!(snap.text[import_span.clone()].starts_with("use std::collections::Type1;"));
        assert!(snap.text[import_span].ends_with("use std::collections::Type6;"));
        let const_span = snap.resolve(&format!("{rev}#11..#16"), None, true).unwrap();
        assert!(snap.text[const_span.clone()].starts_with("const LIMIT_1: usize = 1;"));
        assert!(snap.text[const_span].ends_with("const LIMIT_6: usize = 6;"));

        // A large import preamble covering >50% of the window still folds cleanly
        // instead of tripping the single-long-declaration guard.
        let mut heavy_imports = String::new();
        for i in 1..=30 {
            heavy_imports.push_str(&format!("use crate::mod_{i}::Item{i};\n"));
        }
        heavy_imports.push_str("\npub fn run() {\n    let x = 1;\n    let y = x + 1;\n}\n");
        let mut heavy = Snapshot::from_text("src/heavy.rs", heavy_imports);
        heavy.index("src/heavy.rs").unwrap();
        let heavy_win = heavy
            .window(1, 35)
            .expect("folded preamble should not reject window")
            .display(true);
        assert!(
            heavy_win.contains("#1..#30 L1-30 imports (30 items)\n"),
            "{heavy_win}"
        );
    }

    #[test]
    fn unfolded_imports_drop_doubled_label_and_preserve_modifiers() {
        // Rust: 2 imports (below fold threshold of 3).
        let rs = "use std::fs::File;\npub use crate::model::Order;\n\npub fn run() {}\n";
        let mut rs_snap = Snapshot::from_text("src/lib.rs", rs.into());
        rs_snap.index("src/lib.rs").unwrap();
        let rs_page = rs_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            rs_page.contains("#1 L1-1 import std::fs::File;\n"),
            "{rs_page}"
        );
        assert!(
            rs_page.contains("#2 L2-2 import pub use crate::model::Order;\n"),
            "{rs_page}"
        );
        assert!(!rs_page.contains("import import"), "{rs_page}");

        // TypeScript: 2 imports.
        let ts = "import { tax } from './tax';\nimport type { Order } from './types';\n\nexport function run() {}\n";
        let mut ts_snap = Snapshot::from_text("src/app.ts", ts.into());
        ts_snap.index("src/app.ts").unwrap();
        let ts_page = ts_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            ts_page.contains("#1 L1-1 import { tax } from './tax';\n"),
            "{ts_page}"
        );
        assert!(
            ts_page.contains("#2 L2-2 import type { Order } from './types';\n"),
            "{ts_page}"
        );
        assert!(!ts_page.contains("import import"), "{ts_page}");

        // Python: `from ...` and `import ...`.
        let py = "import os\nfrom pathlib import Path\n\ndef run():\n    return os.name\n";
        let mut py_snap = Snapshot::from_text("app.py", py.into());
        py_snap.index("app.py").unwrap();
        let py_page = py_snap.page("", None, 40, 4096).unwrap().display();
        assert!(py_page.contains("#1 L1-1 import os\n"), "{py_page}");
        assert!(
            py_page.contains("#2 L2-2 import pathlib import Path\n"),
            "{py_page}"
        );
        assert!(!py_page.contains("import import"), "{py_page}");

        // Window without signatures renders `#1 L1-1 import` instead of `import import`.
        let mut win_src = String::from("use std::io;\n\n");
        for i in 1..=6 {
            win_src.push_str(&format!("pub fn f{i}() {{\n    let _ = {i};\n}}\n"));
        }
        let mut win_snap = Snapshot::from_text("src/w.rs", win_src);
        win_snap.index("src/w.rs").unwrap();
        let win_nosig = win_snap.window(1, 20).expect("window").display(false);
        assert!(win_nosig.contains("#1 L1-1 import\n"), "{win_nosig}");
        assert!(!win_nosig.contains("import import"), "{win_nosig}");
    }

    #[test]
    fn polyglot_slim_signature_trims_redundant_keywords_without_losing_semantics() {
        // TypeScript: class, interface, enum, function, export, async, type alias.
        let ts = concat!(
            "class Foo extends Bar {\n  run(): void {}\n}\n",
            "export class Service<T> implements Runner {\n  go(): void {}\n}\n",
            "interface Baz {\n  id: string;\n}\n",
            "export interface Config extends Base {\n  url: string;\n}\n",
            "enum Mode {\n  Fast,\n}\n",
            "export enum State {\n  Open,\n}\n",
            "function qux(a: number, b: string): boolean {\n  return a > b.length;\n}\n",
            "export async function fetchItem(id: string): Promise<void> {}\n",
            "export type UserId = string;\n",
            "export type ComplexConfig = {\n  a: string;\n  b: string;\n  c: string;\n};\n",
        );
        let mut ts_snap = Snapshot::from_text("src/app.ts", ts.into());
        ts_snap.index("src/app.ts").unwrap();
        let ts_rev = ts_snap.revision.clone();
        let ts_out = ts_snap.page("", None, 40, 4096).unwrap().display();
        assert!(ts_out.contains("class Foo  extends Bar\n"), "{ts_out}");
        assert!(
            ts_out.contains("class Service  export <T> implements Runner\n"),
            "{ts_out}"
        );
        assert!(ts_out.contains("interface Baz\n"), "{ts_out}");
        assert!(
            ts_out.contains("interface Config  export extends Base\n"),
            "{ts_out}"
        );
        assert!(ts_out.contains("enum Mode\n"), "{ts_out}");
        assert!(ts_out.contains("enum State  export\n"), "{ts_out}");
        assert!(
            ts_out.contains("function qux  (a: number, b: string): boolean\n"),
            "{ts_out}"
        );
        assert!(
            ts_out.contains("function fetchItem  export async (id: string): Promise<void>\n"),
            "{ts_out}"
        );
        // Never turn `export type UserId = string;` into `export = string;`.
        assert!(
            ts_out.contains("type UserId  export type UserId = string;\n"),
            "{ts_out}"
        );
        assert!(ts_out.contains("type ComplexConfig  export\n"), "{ts_out}");
        // `expand` still returns exact source bytes.
        let qux_span = ts_snap.resolve(&format!("{ts_rev}#1"), None, true).unwrap();
        assert!(ts_snap.text[qux_span].starts_with("class Foo extends Bar {"));

        // Python: class, subclass, def, async def.
        let py = concat!(
            "class Plain:\n    pass\n\n",
            "class Child(Plain):\n    def calc(self, x: int) -> int:\n        return x\n\n",
            "async def load(url: str) -> bytes:\n    return b''\n",
        );
        let mut py_snap = Snapshot::from_text("app.py", py.into());
        py_snap.index("app.py").unwrap();
        let py_out = py_snap.page("", None, 40, 4096).unwrap().display();
        assert!(py_out.contains("#1 L1-2 class Plain\n"), "{py_out}");
        assert!(py_out.contains("class Child  (Plain):\n"), "{py_out}");
        assert!(
            py_out.contains("function Child::calc  (self, x: int) -> int:\n"),
            "{py_out}"
        );
        assert!(
            py_out.contains("function load  async (url: str) -> bytes:\n"),
            "{py_out}"
        );

        // Go: struct, interface, generic struct, free function, receiver method.
        let go = concat!(
            "package demo\n\n",
            "type Item struct {\n\tID string\n}\n\n",
            "type Store interface {\n\tGet(id string) Item\n}\n\n",
            "type Cache[K comparable, V any] struct {\n\tm map[K]V\n}\n\n",
            "func run(id string) error {\n\treturn nil\n}\n\n",
            "func (i *Item) Save() error {\n\treturn nil\n}\n",
        );
        let mut go_snap = Snapshot::from_text("demo.go", go.into());
        go_snap.index("demo.go").unwrap();
        let go_out = go_snap.page("", None, 40, 4096).unwrap().display();
        assert!(go_out.contains("type Item  struct\n"), "{go_out}");
        assert!(go_out.contains("type Store  interface\n"), "{go_out}");
        assert!(
            go_out.contains("type Cache  [K comparable, V any] struct\n"),
            "{go_out}"
        );
        assert!(
            go_out.contains("function run  (id string) error\n"),
            "{go_out}"
        );
        // Receiver `(i *Item)` is preserved untouched, and the method is qualified with its owner.
        assert!(
            go_out.contains("method Item::Save  func (i *Item) Save() error\n"),
            "{go_out}"
        );
    }

    #[test]
    fn read_many_hoists_common_prefix_only_when_deep_and_strictly_smaller() {
        assert_eq!(
            hoistable_read_prefix(&["packages/billing/src/a.ts".into()]),
            None
        );
        assert_eq!(
            hoistable_read_prefix(&["src/a.rs".into(), "src/b.rs".into()]),
            None,
            "1-segment prefix should not hoist"
        );
        assert_eq!(
            hoistable_read_prefix(&["a/b/x.rs".into(), "a/b/y.rs".into()]),
            None,
            "2 files with 4-byte prefix: `base: a/b/\\n` (11 B) is not smaller than 8 B"
        );
        assert_eq!(
            hoistable_read_prefix(&["a/b/x.rs".into(), "a/b/y.rs".into(), "a/b/z.rs".into()]),
            Some("a/b/".into()),
            "3 files with 4-byte prefix: 11 B < 12 B"
        );
        assert_eq!(
            hoistable_read_prefix(&[
                "packages/billing/src/a.ts".into(),
                "packages/billing/src/b.ts".into(),
            ]),
            Some("packages/billing/src/".into())
        );
        assert_eq!(
            hoistable_read_prefix(&[
                "packages/billing/src/a.ts".into(),
                "packages/auth/src/b.ts".into(),
            ]),
            None,
            "only 1 common directory segment (`packages/`)"
        );
    }

    pub(super) fn test_workspace(root: &Path) -> Workspace {
        Workspace::discover(Some(root)).expect("discover temp workspace")
    }

    fn default_skeleton_opts(budget: usize) -> SkeletonOptions<'static> {
        SkeletonOptions {
            budget,
            filter: "",
            kind: "",
            limit: None,
            max_depth: None,
            json_mode: false,
            fresh: false,
            can_dedup: false,
        }
    }

    fn extract_file_revision(skeleton: &str, rel_path: &str) -> String {
        let marker = format!("=== {rel_path} (");
        let line = skeleton
            .lines()
            .find(|line| line.starts_with(&marker))
            .unwrap_or_else(|| panic!("missing header for {rel_path} in:\n{skeleton}"));
        line.split(" · rev ")
            .nth(1)
            .and_then(|rest| rest.strip_suffix(" ==="))
            .unwrap_or_else(|| panic!("missing rev in header: {line}"))
            .to_owned()
    }

    fn extract_row_id(skeleton: &str, rel_path: &str, needle: &str) -> usize {
        let marker = format!("=== {rel_path} (");
        let mut in_section = false;
        for line in skeleton.lines() {
            if line.starts_with("=== ") {
                in_section = line.starts_with(&marker);
                continue;
            }
            if in_section && line.contains(needle) {
                let rest = line.strip_prefix('#').expect("row starts with #");
                let digits = rest
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .expect("row digits");
                return digits.parse::<usize>().expect("numeric row id");
            }
        }
        panic!("missing row `{needle}` under `{rel_path}` in:\n{skeleton}");
    }

    #[test]
    fn directory_skeleton_multilang_compression_and_expand_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("rust")).unwrap();
        fs::create_dir_all(pkg.join("web")).unwrap();
        fs::create_dir_all(pkg.join("docs")).unwrap();

        // Rich Rust module (~9 KB): imports, constants, public types/traits/fns, and inline test module.
        let mut rust_src = String::from(concat!(
            "use std::collections::BTreeMap;\n",
            "use std::collections::HashSet;\n",
            "use std::fmt;\n",
            "use std::path::PathBuf;\n\n",
            "const C1: usize = 1;\n",
            "const C2: usize = 2;\n",
            "const C3: usize = 3;\n",
            "const C4: usize = 4;\n",
            "const C5: usize = 5;\n\n",
            "pub struct BillingLedger {\n",
            "    entries: BTreeMap<String, i64>,\n",
            "    seen: HashSet<String>,\n",
            "    root: PathBuf,\n",
            "}\n\n",
            "pub trait Pricer {\n",
            "    fn quote(&self, sku: &str, qty: u32) -> i64;\n",
            "}\n\n",
            "pub enum InvoiceStatus {\n",
            "    Draft,\n",
            "    Issued,\n",
            "    Paid,\n",
            "}\n\n",
            "impl BillingLedger {\n",
            "    pub fn record_charge(&mut self, account: &str, cents: i64) -> Result<i64, fmt::Error> {\n",
        ));
        for i in 0..40 {
            rust_src.push_str(&format!(
                "        let step_{i} = cents.saturating_add({i} * 17) ^ 0x55;\n"
            ));
        }
        rust_src.push_str(concat!(
            "        let total = self.entries.entry(account.to_owned()).or_insert(0);\n",
            "        *total += cents + step_39 - step_39;\n",
            "        self.seen.insert(account.to_owned());\n",
            "        Ok(*total)\n",
            "    }\n\n",
            "    pub fn balance(&self, account: &str) -> i64 {\n",
        ));
        for i in 0..35 {
            rust_src.push_str(&format!(
                "        let _check_{i} = account.len().saturating_add({i});\n"
            ));
        }
        rust_src.push_str(concat!(
            "        self.entries.get(account).copied().unwrap_or_default()\n",
            "    }\n",
            "}\n\n",
            "pub fn reconcile_batch(items: &[(&str, i64)], root: PathBuf) -> BillingLedger {\n",
        ));
        for i in 0..35 {
            rust_src.push_str(&format!(
                "    let _audit_{i} = items.len().wrapping_mul({i} + 1);\n"
            ));
        }
        rust_src.push_str(concat!(
            "    let mut ledger = BillingLedger { entries: BTreeMap::new(), seen: HashSet::new(), root };\n",
            "    for &(acct, cents) in items {\n",
            "        let _ = ledger.record_charge(acct, cents);\n",
            "    }\n",
            "    ledger\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n",
            "    #[test]\n",
            "    fn test_reconcile() {\n",
            "        let _ = reconcile_batch(&[(\"a\", 100)], PathBuf::new());\n",
            "    }\n",
            "    #[test]\n",
            "    fn test_balance() {\n",
            "        let _ = reconcile_batch(&[], PathBuf::new()).balance(\"a\");\n",
            "    }\n",
            "}\n",
        ));

        // Rich TypeScript module (~7 KB): imports, exported interface/class/async function.
        let mut ts_src = String::from(concat!(
            "import { formatCurrency } from './currency';\n",
            "import { fetchJson } from './http';\n",
            "import { AuditLogger } from './audit';\n",
            "import type { TenantId } from './tenant';\n\n",
            "export interface CheckoutQuote {\n",
            "  subtotalCents: number;\n",
            "  taxCents: number;\n",
            "  totalCents: number;\n",
            "}\n\n",
            "export class CheckoutClient {\n",
            "  async submitOrder(tenant: TenantId, sku: string, qty: number): Promise<CheckoutQuote> {\n",
        ));
        for i in 0..45 {
            ts_src.push_str(&format!(
                "    const traceStep{i} = `${{tenant}}:${{sku}}:${{qty + {i}}}`;\n"
            ));
        }
        ts_src.push_str(concat!(
            "    return { subtotalCents: qty * 100, taxCents: qty * 8, totalCents: qty * 108 };\n",
            "  }\n",
            "}\n\n",
            "export async function fetchInvoiceSummary(id: string): Promise<string> {\n",
        ));
        for i in 0..45 {
            ts_src.push_str(&format!(
                "  const payloadChunk{i} = `chunk-{i}-${{id}}`.trim().toLowerCase();\n"
            ));
        }
        ts_src.push_str("  return `invoice:${id}`;\n}\n");

        // Rich Markdown runbook (~4 KB): headings + long prose + fenced code blocks.
        let mut md_src = String::from("# Billing Architecture\n\n");
        for i in 0..20 {
            md_src.push_str(&format!(
                "Paragraph {i}: Every billing write flows through idempotent ledger batches with strict currency validation and replay safety.\n\n"
            ));
        }
        md_src.push_str("## Reconciliation Pipeline\n\n");
        for i in 0..18 {
            md_src.push_str(&format!(
                "Stage {i}: Verify settled charges against checkout quotes and emit structured audit records to cold storage.\n\n"
            ));
        }
        md_src.push_str("## Failure Recovery\n\nReplay dead-letter batches via the CLI.\n");

        fs::write(pkg.join("rust/ledger.rs"), &rust_src).unwrap();
        fs::write(pkg.join("web/checkout.ts"), &ts_src).unwrap();
        fs::write(pkg.join("docs/guide.md"), &md_src).unwrap();
        let raw_total = rust_src.len() + ts_src.len() + md_src.len();

        let ws = test_workspace(dir.path());
        let target = resolve_read_target(&ws, "pkg", false).unwrap();
        assert!(matches!(target, ReadTarget::Dir { ref relative, .. } if relative == "pkg"));

        let output =
            build_skeleton_output(&ws, &[target], &default_skeleton_opts(4096), None).unwrap();
        let skeleton = String::from_utf8(output.bytes).unwrap();

        // Header + 75-95% byte reduction.
        assert!(
            skeleton.starts_with("skeleton pkg/ · 3/3 files · "),
            "{skeleton}"
        );
        let reduction = 1.0 - (skeleton.len() as f64 / raw_total as f64);
        assert!(
            reduction >= 0.75,
            "expected >= 75% reduction, got {:.1}% ({} B vs {} B raw):\n{skeleton}",
            reduction * 100.0,
            skeleton.len(),
            raw_total
        );
        assert!(skeleton.len() <= 4096);

        // 100% of exported types, traits, classes, interfaces, function signatures & headings preserved.
        for expected in [
            "=== docs/guide.md (",
            "h1 Billing Architecture",
            "h2 Reconciliation Pipeline",
            "h2 Failure Recovery",
            "=== rust/ledger.rs (",
            "imports (4 items)",
            "constants (5 items)",
            "struct BillingLedger  pub struct BillingLedger",
            "trait Pricer  pub trait Pricer",
            "enum InvoiceStatus  pub enum InvoiceStatus",
            "method BillingLedger::record_charge  pub fn record_charge(&mut self, account: &str, cents: i64) -> Result<i64, fmt::Error>",
            "method BillingLedger::balance  pub fn balance(&self, account: &str) -> i64",
            "function reconcile_batch  pub fn reconcile_batch(items: &[(&str, i64)], root: PathBuf) -> BillingLedger",
            "module tests  (3 inner)",
            "=== web/checkout.ts (",
            "interface CheckoutQuote  export",
            "class CheckoutClient  export",
            "method CheckoutClient::submitOrder  async submitOrder(tenant: TenantId, sku: string, qty: number): Promise<CheckoutQuote>",
            "function fetchInvoiceSummary  export async (id: string): Promise<string>",
        ] {
            assert!(
                skeleton.contains(expected),
                "missing `{expected}` in:\n{skeleton}"
            );
        }
        // Function bodies must NOT appear in the skeleton.
        assert!(!skeleton.contains("step_39"), "{skeleton}");
        assert!(!skeleton.contains("payloadChunk44"), "{skeleton}");

        // Exact `REV#N` round-trip expandability on both Rust and TypeScript files.
        let rust_rev = extract_file_revision(&skeleton, "rust/ledger.rs");
        let rust_fn_id = extract_row_id(&skeleton, "rust/ledger.rs", "function reconcile_batch");
        let mut rust_snap = Snapshot::open(&ws, "pkg/rust/ledger.rs").unwrap();
        rust_snap.index("pkg/rust/ledger.rs").unwrap();
        let rust_span = rust_snap
            .resolve(&format!("{rust_rev}#{rust_fn_id}"), None, true)
            .unwrap();
        assert!(
            rust_snap.text[rust_span.clone()].starts_with("pub fn reconcile_batch("),
            "unexpected expanded Rust span: {}",
            &rust_snap.text[rust_span]
        );
        assert!(rust_snap.text[rust_span].contains("_audit_34"));

        let ts_rev = extract_file_revision(&skeleton, "web/checkout.ts");
        let ts_fn_id = extract_row_id(&skeleton, "web/checkout.ts", "function fetchInvoiceSummary");
        let mut ts_snap = Snapshot::open(&ws, "pkg/web/checkout.ts").unwrap();
        ts_snap.index("pkg/web/checkout.ts").unwrap();
        let ts_span = ts_snap
            .resolve(&format!("{ts_rev}#{ts_fn_id}"), None, true)
            .unwrap();
        assert!(
            ts_snap.text[ts_span.clone()].starts_with("export async function fetchInvoiceSummary("),
            "unexpected expanded TS span: {}",
            &ts_snap.text[ts_span]
        );
        assert!(ts_snap.text[ts_span].contains("payloadChunk44"));
    }

    #[test]
    fn directory_skeleton_match_filters_across_files_and_supports_or_terms() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("billing.rs"),
            concat!(
                "pub struct Invoice {\n    pub total: u64,\n}\n",
                "pub fn issue_invoice() -> Invoice {\n    Invoice { total: 0 }\n}\n",
                "#[cfg(test)]\nmod tests {\n    fn test_billing_edge() {}\n}\n",
            ),
        )
        .unwrap();
        fs::write(
            app.join("schema.sql"),
            "CREATE TABLE purchase_orders (\n  order_id INTEGER PRIMARY KEY\n);\n",
        )
        .unwrap();
        fs::write(
            app.join("unrelated.ts"),
            "export function greet(name: string): string {\n  return name;\n}\n",
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let target = resolve_read_target(&ws, "app", false).unwrap();

        let opts = SkeletonOptions {
            filter: "Invoice|purchase_orders",
            ..default_skeleton_opts(4096)
        };
        let out = String::from_utf8(
            build_skeleton_output(&ws, std::slice::from_ref(&target), &opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(
            out.starts_with("skeleton app/ · 2/3 files · ")
                && out.contains("match \"Invoice|purchase_orders\""),
            "{out}"
        );
        assert!(out.contains("=== billing.rs ("), "{out}");
        assert!(out.contains("struct Invoice"), "{out}");
        assert!(out.contains("function issue_invoice"), "{out}");
        assert!(out.contains("=== schema.sql ("), "{out}");
        assert!(out.contains("table purchase_orders"), "{out}");
        assert!(
            !out.contains("unrelated.ts"),
            "non-matching file should be omitted:\n{out}"
        );

        // `--match` does not fold `mod tests`, so matching test functions are still discoverable.
        let test_opts = SkeletonOptions {
            filter: "test_billing_edge",
            ..default_skeleton_opts(4096)
        };
        let test_out = String::from_utf8(
            build_skeleton_output(&ws, std::slice::from_ref(&target), &test_opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(
            test_out.contains("function tests::test_billing_edge"),
            "{test_out}"
        );

        // Zero matches yields a clean empty skeleton message.
        let miss_opts = SkeletonOptions {
            filter: "definitely_missing_xyz",
            ..default_skeleton_opts(4096)
        };
        let miss_out = String::from_utf8(
            build_skeleton_output(&ws, &[target], &miss_opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(
            miss_out.starts_with("skeleton app/ · 0/3 files"),
            "{miss_out}"
        );
        assert!(miss_out.contains("no matching entries"), "{miss_out}");
    }

    #[test]
    fn directory_skeleton_strict_budget_fair_allocation_and_remaining_summary() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("modules");
        fs::create_dir_all(&repo).unwrap();

        // 1 huge file with 45 public structs/functions.
        let mut giant = String::from("use std::io;\nuse std::fs;\nuse std::path::Path;\n\n");
        for i in 0..45 {
            giant.push_str(&format!(
                "pub struct GiantRecord{i} {{\n    pub id: u64,\n}}\npub fn process_giant_{i}(x: u64) -> u64 {{\n    x + {i}\n}}\n\n"
            ));
        }
        fs::write(repo.join("00_giant.rs"), &giant).unwrap();

        // 24 structured Rust/TS modules.
        for i in 1..=14 {
            fs::write(
                repo.join(format!("mod_{i:02}.rs")),
                format!(
                    "pub struct Service{i} {{\n    pub port: u16,\n}}\npub fn start_service_{i}(port: u16) -> Service{i} {{\n    Service{i} {{ port }}\n}}\npub fn stop_service_{i}(svc: Service{i}) {{\n    let _ = svc.port;\n}}\n"
                ),
            )
            .unwrap();
        }
        for i in 15..=24 {
            fs::write(
                repo.join(format!("view_{i:02}.ts")),
                format!(
                    "export interface Panel{i} {{\n  title: string;\n}}\nexport function renderPanel{i}(p: Panel{i}): string {{\n  return p.title;\n}}\n"
                ),
            )
            .unwrap();
        }
        // 5 unstructured plain text files (lowest structural priority).
        for i in 1..=5 {
            fs::write(
                repo.join(format!("notes_{i:02}.txt")),
                format!("plain note line {i}\nanother line\n"),
            )
            .unwrap();
        }

        let ws = test_workspace(dir.path());
        let target = resolve_read_target(&ws, "modules", false).unwrap();

        // Strict budget enforcement across multiple ceilings.
        for budget in [4096usize, 2048, 1024, 512] {
            let out = String::from_utf8(
                build_skeleton_output(
                    &ws,
                    std::slice::from_ref(&target),
                    &default_skeleton_opts(budget),
                    None,
                )
                .unwrap()
                .bytes,
            )
            .unwrap();
            assert!(
                out.len() <= budget,
                "budget {budget} exceeded: got {} bytes:\n{out}",
                out.len()
            );
            let shown_headers = out.lines().filter(|l| l.starts_with("=== ")).count();
            assert!(
                shown_headers >= 2,
                "budget {budget}: giant file must not starve other files (only {shown_headers} shown):\n{out}"
            );
            assert!(
                out.contains("more file"),
                "budget {budget}: expected remaining-files summary:\n{out}"
            );
            if budget >= 1024 {
                assert!(
                    out.contains("Next: "),
                    "budget {budget}: expected Next hint:\n{out}"
                );
                assert!(
                    out.contains("read ") && out.contains("--outline"),
                    "budget {budget}: expected `read <file> --outline` hint:\n{out}"
                );
            }
            // At 4 KB, plain text notes are ranked below all 25 code modules so they stay omitted.
            if budget == 4096 {
                assert!(
                    !out.contains("=== notes_01.txt"),
                    "code modules should take priority over plain .txt files:\n{out}"
                );
                assert!(
                    shown_headers >= 10,
                    "expected fair coverage of >= 10 files at 4 KB, got {shown_headers}:\n{out}"
                );
            }
        }
    }

    #[test]
    fn directory_skeleton_rejects_outside_workspace_and_skips_ignored_binary_lockfiles() {
        let outer = tempfile::tempdir().unwrap();
        let outside_dir = outer.path().join("outside");
        let ws_root = outer.path().join("repo");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("secret.rs"), "pub fn secret() {}\n").unwrap();

        fs::create_dir_all(ws_root.join("src/nested/deep")).unwrap();
        fs::create_dir_all(ws_root.join("src/.git")).unwrap();
        fs::create_dir_all(ws_root.join("src/.justless")).unwrap();
        fs::create_dir_all(ws_root.join("src/target")).unwrap();
        fs::create_dir_all(ws_root.join("src/node_modules/pkg")).unwrap();

        fs::write(
            ws_root.join(".gitignore"),
            "ignored_by_git.rs\ngenerated/\n",
        )
        .unwrap();
        fs::write(ws_root.join(".justlessignore"), "ignored_by_jl.rs\n").unwrap();
        fs::create_dir_all(ws_root.join("src/generated")).unwrap();

        // Included files.
        fs::write(
            ws_root.join("src/top.rs"),
            "pub fn top_entry() -> usize {\n    1\n}\n",
        )
        .unwrap();
        fs::write(
            ws_root.join("src/nested/mid.rs"),
            "pub fn mid_entry() -> usize {\n    2\n}\n",
        )
        .unwrap();
        fs::write(
            ws_root.join("src/nested/deep/leaf.rs"),
            "pub fn leaf_entry() -> usize {\n    3\n}\n",
        )
        .unwrap();

        // Excluded / ignored / lockfile / binary files.
        fs::write(ws_root.join("src/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(ws_root.join("src/.justless/index.json"), "{}\n").unwrap();
        fs::write(ws_root.join("src/target/built.rs"), "pub fn built() {}\n").unwrap();
        fs::write(
            ws_root.join("src/node_modules/pkg/index.js"),
            "export function dep() {}\n",
        )
        .unwrap();
        fs::write(
            ws_root.join("src/ignored_by_git.rs"),
            "pub fn git_ignored() {}\n",
        )
        .unwrap();
        fs::write(
            ws_root.join("src/generated/gen.rs"),
            "pub fn generated() {}\n",
        )
        .unwrap();
        fs::write(
            ws_root.join("src/ignored_by_jl.rs"),
            "pub fn jl_ignored() {}\n",
        )
        .unwrap();
        fs::write(ws_root.join("src/Cargo.lock"), "# lockfile\nversion = 3\n").unwrap();
        fs::write(
            ws_root.join("src/package-lock.json"),
            "{\"lockfileVersion\":3}\n",
        )
        .unwrap();
        fs::write(ws_root.join("src/blob.bin"), b"\x00\x01\x02PNG\x00binary").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, ws_root.join("escape_link")).unwrap();
        }

        let ws = test_workspace(&ws_root);

        // Reject directories outside the workspace.
        assert!(
            resolve_read_target(&ws, "../outside", false)
                .unwrap_err()
                .to_string()
                .contains("outside the workspace")
        );
        assert!(
            resolve_read_target(&ws, "..", false)
                .unwrap_err()
                .to_string()
                .contains("outside the workspace")
        );
        assert!(
            resolve_read_target(&ws, outside_dir.to_str().unwrap(), false)
                .unwrap_err()
                .to_string()
                .contains("outside the workspace")
        );
        #[cfg(unix)]
        {
            assert!(
                resolve_read_target(&ws, "escape_link", false)
                    .unwrap_err()
                    .to_string()
                    .contains("outside the workspace")
            );
        }

        // Recursive walk includes only valid workspace source files.
        let src_target = resolve_read_target(&ws, "src", false).unwrap();
        let out = String::from_utf8(
            build_skeleton_output(
                &ws,
                std::slice::from_ref(&src_target),
                &default_skeleton_opts(4096),
                None,
            )
            .unwrap()
            .bytes,
        )
        .unwrap();
        assert!(out.starts_with("skeleton src/ · 3/3 files"), "{out}");
        assert!(out.contains("top_entry"), "{out}");
        assert!(out.contains("mid_entry"), "{out}");
        assert!(out.contains("leaf_entry"), "{out}");
        for forbidden in [
            "HEAD",
            "index.json",
            "built.rs",
            "node_modules",
            "ignored_by_git",
            "generated",
            "ignored_by_jl",
            "Cargo.lock",
            "package-lock.json",
            "blob.bin",
            "secret",
        ] {
            assert!(
                !out.contains(forbidden),
                "excluded item `{forbidden}` leaked into skeleton:\n{out}"
            );
        }

        // `--depth 1` restricts walk to direct children only.
        let depth1_opts = SkeletonOptions {
            max_depth: Some(1),
            ..default_skeleton_opts(4096)
        };
        let depth1_out = String::from_utf8(
            build_skeleton_output(&ws, &[src_target], &depth1_opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(
            depth1_out.starts_with("skeleton src/ · 1/1 files"),
            "{depth1_out}"
        );
        assert!(depth1_out.contains("top_entry"), "{depth1_out}");
        assert!(!depth1_out.contains("mid_entry"), "{depth1_out}");
        assert!(!depth1_out.contains("leaf_entry"), "{depth1_out}");
    }

    #[test]
    fn directory_skeleton_json_mixed_targets_base_hoisting_and_session_dedup() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packages/core/api")).unwrap();
        fs::create_dir_all(dir.path().join("packages/core/db")).unwrap();
        fs::write(
            dir.path().join("packages/core/api/routes.ts"),
            "export function handleHealth(): string {\n  return 'ok';\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("packages/core/db/pool.rs"),
            concat!(
                "pub struct Pool {\n    pub size: usize,\n}\n",
                "pub fn connect(size: usize) -> Pool {\n    Pool { size }\n}\n",
                "pub fn acquire(pool: &Pool) -> usize {\n    pool.size\n}\n",
                "pub fn release(pool: &Pool, slot: usize) -> usize {\n    pool.size + slot\n}\n",
                "pub fn health_check(pool: &Pool) -> bool {\n    pool.size > 0\n}\n",
                "pub fn drain(pool: &mut Pool) {\n    pool.size = 0;\n}\n",
                "pub fn resize(pool: &mut Pool, next: usize) {\n    pool.size = next;\n}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("README.md"),
            "# Core Package\n\nOverview text.\n",
        )
        .unwrap();

        let ws = test_workspace(dir.path());

        // 1. Multi-dir with common deep prefix hoists `base: packages/core/`.
        let api_dir = resolve_read_target(&ws, "packages/core/api", false).unwrap();
        let db_dir = resolve_read_target(&ws, "packages/core/db", false).unwrap();
        let multi_out = String::from_utf8(
            build_skeleton_output(
                &ws,
                &[api_dir.clone(), db_dir.clone()],
                &default_skeleton_opts(4096),
                None,
            )
            .unwrap()
            .bytes,
        )
        .unwrap();
        assert!(multi_out.contains("base: packages/core/\n"), "{multi_out}");
        assert!(multi_out.contains("=== api/routes.ts ("), "{multi_out}");
        assert!(multi_out.contains("=== db/pool.rs ("), "{multi_out}");

        // 2. Mixed DIR + FILE deduplicates overlapping files and includes standalone file.
        let dup_file = resolve_read_target(&ws, "packages/core/db/pool.rs", false).unwrap();
        let readme_file = resolve_read_target(&ws, "README.md", false).unwrap();
        let mixed_out = String::from_utf8(
            build_skeleton_output(
                &ws,
                &[db_dir.clone(), dup_file, readme_file],
                &default_skeleton_opts(4096),
                None,
            )
            .unwrap()
            .bytes,
        )
        .unwrap();
        assert!(
            mixed_out.contains("· 2/2 files · "),
            "overlapping file should be deduplicated:\n{mixed_out}"
        );
        assert_eq!(
            mixed_out.matches("=== packages/core/db/pool.rs (").count(),
            1,
            "pool.rs section should appear once:\n{mixed_out}"
        );
        assert!(mixed_out.contains("=== README.md ("), "{mixed_out}");

        // 3. `--json` structured output with tight budget populates `files` and `omitted_files`.
        let json_opts = SkeletonOptions {
            json_mode: true,
            ..default_skeleton_opts(4096)
        };
        let json_bytes = build_skeleton_output(&ws, &[api_dir, db_dir], &json_opts, None)
            .unwrap()
            .bytes;
        let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
        assert_eq!(parsed["mode"], "skeleton");
        assert_eq!(parsed["base"], "packages/core/");
        assert_eq!(parsed["shown_files"], 2);
        assert_eq!(parsed["total_files"], 2);
        let files = parsed["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["file"], "packages/core/api/routes.ts");
        assert_eq!(files[0]["rel_path"], "api/routes.ts");
        assert_eq!(files[0]["revision"].as_str().unwrap().len(), 24);
        assert_eq!(files[0]["truncated"], false);
        assert!(!files[0]["entries"].as_array().unwrap().is_empty());
        assert_eq!(files[1]["file"], "packages/core/db/pool.rs");
        assert!(parsed["omitted_files"].as_array().unwrap().is_empty());

        // 4. Session dedup collapses unchanged complete files on second read; `--fresh` restores full output.
        let pkg_dir = resolve_read_target(&ws, "packages/core", false).unwrap();
        let session_opts = SkeletonOptions {
            can_dedup: true,
            ..default_skeleton_opts(4096)
        };
        let mut mem1 = justless_state::seen::Memory::open(&ws, Some("skel-sess"), false);
        let first = String::from_utf8(
            build_skeleton_output(
                &ws,
                std::slice::from_ref(&pkg_dir),
                &session_opts,
                mem1.as_mut(),
            )
            .unwrap()
            .bytes,
        )
        .unwrap();
        if let Some(m) = mem1 {
            m.save(&ws);
        }
        assert!(first.contains("struct Pool"), "{first}");

        let mut mem2 = justless_state::seen::Memory::open(&ws, Some("skel-sess"), false);
        let second = String::from_utf8(
            build_skeleton_output(
                &ws,
                std::slice::from_ref(&pkg_dir),
                &session_opts,
                mem2.as_mut(),
            )
            .unwrap()
            .bytes,
        )
        .unwrap();
        if let Some(m) = mem2 {
            m.save(&ws);
        }
        assert!(
            second.contains("outline unchanged"),
            "second session read should dedup unchanged files:\n{second}"
        );
        assert!(second.len() < first.len());

        let fresh_opts = SkeletonOptions {
            fresh: true,
            ..session_opts
        };
        let mut mem3 = justless_state::seen::Memory::open(&ws, Some("skel-sess"), true);
        let third = String::from_utf8(
            build_skeleton_output(&ws, &[pkg_dir], &fresh_opts, mem3.as_mut())
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(third.contains("struct Pool"), "{third}");
        assert!(!third.contains("outline unchanged"), "{third}");

        // 5. CLI flag parsing supports `--max-bytes`, `--budget`, `--depth`, `--match`, `--json`, and default `read DIR`.
        let read_cmd = commands()
            .into_iter()
            .find(|cmd| cmd.get_name() == "read")
            .unwrap();
        let m1 = read_cmd
            .clone()
            .try_get_matches_from([
                "read",
                "packages/core",
                "--max-bytes",
                "1024",
                "--depth",
                "2",
                "--match",
                "Pool",
                "--json",
            ])
            .unwrap();
        assert_eq!(m1.value_of("budget"), Some("1024"));
        assert_eq!(m1.value_of("depth"), Some("2"));
        assert_eq!(m1.value_of("match"), Some("Pool"));
        assert!(m1.is_present("json"));

        let m2 = read_cmd
            .try_get_matches_from(["read", "packages/core", "README.md"])
            .unwrap();
        let vals: Vec<&str> = m2.values_of("file").unwrap().collect();
        assert_eq!(vals, ["packages/core", "README.md"]);
    }

    #[test]
    fn ipynb_outline_strips_base64_surfaces_errors_and_expands_exact_cell() {
        let png_b64 = format!("iVBORw0KGgo{}", "QkJC".repeat(13_000));
        let notebook = serde_json::to_string_pretty(&serde_json::json!({
            "cells": [
                {
                    "cell_type": "markdown",
                    "metadata": {},
                    "source": ["# Sales Pipeline\n", "Quarterly forecast notebook."]
                },
                {
                    "cell_type": "code",
                    "execution_count": 1,
                    "metadata": {"tags": ["chart"]},
                    "outputs": [
                        {
                            "output_type": "display_data",
                            "data": {
                                "image/png": png_b64,
                                "text/plain": ["<Figure size 640x480 with 1 Axes>"]
                            },
                            "metadata": {}
                        }
                    ],
                    "source": [
                        "# Render revenue chart\n",
                        "import matplotlib.pyplot as plt\n",
                        "def build_chart(df):\n",
                        "    return df.plot()\n"
                    ]
                },
                {
                    "cell_type": "code",
                    "execution_count": 2,
                    "metadata": {},
                    "outputs": [
                        {
                            "output_type": "error",
                            "ename": "ZeroDivisionError",
                            "evalue": "\u{1b}[31mdivision by zero\u{1b}[0m",
                            "traceback": ["Traceback (most recent call last):", "ZeroDivisionError: division by zero"]
                        }
                    ],
                    "source": [
                        "# Margin check\n",
                        "ratio = total / 0\n"
                    ]
                },
                {
                    "cell_type": "raw",
                    "metadata": {},
                    "source": ["Raw appendix notes"]
                }
            ],
            "metadata": {"kernelspec": {"language": "python"}},
            "nbformat": 4,
            "nbformat_minor": 5
        }))
        .unwrap();

        let mut snap = Snapshot::from_text("notebooks/analysis.ipynb", notebook.clone());
        snap.index("notebooks/analysis.ipynb").unwrap();
        assert!(snap.is_notebook);
        let outline = snap.page("", None, 40, 4096).unwrap().display();

        assert!(
            outline.len() * 20 < notebook.len(),
            "expected >95% reduction: outline={} raw={}\n{outline}",
            outline.len(),
            notebook.len()
        );
        assert!(
            outline.contains("#1 ") && outline.contains(" md # Sales Pipeline"),
            "{outline}"
        );
        assert!(
            outline.contains("#2 ")
                && outline.contains(" cell [1] def build_chart(df):")
                && outline.contains("(+output:")
                && outline.contains("image/png)"),
            "{outline}"
        );
        assert!(
            !outline.contains("iVBORw0KGgo") && !outline.contains("QkJCQkJC"),
            "base64 payload must be absent from outline:\n{outline}"
        );
        assert!(
            outline.contains("#3 ")
                && outline.contains(" cell [2] ratio = total / 0")
                && outline.contains("[error: ZeroDivisionError: division by zero]"),
            "{outline}"
        );
        assert!(
            outline.contains("#4 ") && outline.contains(" raw Raw appendix notes"),
            "{outline}"
        );

        // Exact expand on cell #2 returns the exact JSON object bytes in the original file.
        let cell2_span = snap
            .resolve(&format!("{}#2", snap.revision), None, false)
            .unwrap();
        let expanded = &snap.text[cell2_span];
        assert!(expanded.starts_with('{') && expanded.ends_with('}'));
        let parsed_cell: serde_json::Value = serde_json::from_str(expanded).unwrap();
        assert_eq!(parsed_cell["cell_type"], "code");
        assert_eq!(parsed_cell["execution_count"], 1);
        assert!(expanded.contains("def build_chart(df):"));
        assert!(expanded.contains("iVBORw0KGgo"));
    }

    #[test]
    fn ipynb_invalid_or_non_notebook_falls_back_cleanly() {
        let mut corrupt = Snapshot::from_text(
            "broken.ipynb",
            "{ not valid json\nline 2\nline 3\n".to_owned(),
        );
        corrupt.index("broken.ipynb").unwrap();
        assert!(!corrupt.is_notebook);
        let corrupt_out = corrupt.page("", None, 40, 4096).unwrap().display();
        assert!(corrupt_out.contains("lines-1"), "{corrupt_out}");

        let mut non_nb = Snapshot::from_text(
            "plain.ipynb",
            "{\n  \"name\": \"not-a-notebook\",\n  \"version\": 1\n}\n".to_owned(),
        );
        non_nb.index("plain.ipynb").unwrap();
        assert!(!non_nb.is_notebook);
        let non_nb_out = non_nb.page("", None, 40, 4096).unwrap().display();
        assert!(!non_nb_out.is_empty());

        let mut empty_cells = Snapshot::from_text(
            "empty.ipynb",
            "{\n  \"cells\": [],\n  \"nbformat\": 4\n}\n".to_owned(),
        );
        empty_cells.index("empty.ipynb").unwrap();
        assert!(!empty_cells.is_notebook);
    }

    #[test]
    fn directory_skeleton_includes_ipynb_with_compact_cells() {
        let dir = tempfile::tempdir().unwrap();
        let nb_dir = dir.path().join("notebooks");
        fs::create_dir_all(&nb_dir).unwrap();

        let png_b64 = format!("iVBORw0KGgo{}", "QUFB".repeat(13_000));
        let raw_nb = serde_json::to_string_pretty(&serde_json::json!({
            "cells": [
                {
                    "cell_type": "markdown",
                    "metadata": {},
                    "source": ["# Exploration\n"]
                },
                {
                    "cell_type": "code",
                    "execution_count": 1,
                    "metadata": {},
                    "outputs": [{
                        "output_type": "display_data",
                        "data": {"image/png": png_b64},
                        "metadata": {}
                    }],
                    "source": ["def compute_metrics(df):\n", "    return df.describe()\n"]
                },
                {
                    "cell_type": "code",
                    "execution_count": 2,
                    "metadata": {},
                    "outputs": [{
                        "output_type": "error",
                        "ename": "ValueError",
                        "evalue": "empty frame",
                        "traceback": []
                    }],
                    "source": ["assert not df.empty\n"]
                }
            ],
            "metadata": {},
            "nbformat": 4,
            "nbformat_minor": 5
        }))
        .unwrap();
        fs::write(nb_dir.join("explore.ipynb"), &raw_nb).unwrap();
        fs::write(
            nb_dir.join("helper.py"),
            "def load_csv(path: str):\n    return open(path).read()\n",
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let target = resolve_read_target(&ws, "notebooks", false).unwrap();
        let skeleton = String::from_utf8(
            build_skeleton_output(&ws, &[target], &default_skeleton_opts(4096), None)
                .unwrap()
                .bytes,
        )
        .unwrap();

        assert!(skeleton.contains("=== explore.ipynb ("), "{skeleton}");
        assert!(skeleton.contains("=== helper.py ("), "{skeleton}");
        assert!(skeleton.contains("md # Exploration"), "{skeleton}");
        assert!(
            skeleton.contains("cell [1] def compute_metrics(df):")
                && skeleton.contains("image/png)"),
            "{skeleton}"
        );
        assert!(
            skeleton.contains("[error: ValueError: empty frame]"),
            "{skeleton}"
        );
        assert!(!skeleton.contains("iVBORw0KGgo"), "{skeleton}");
        assert!(skeleton.len() * 10 < raw_nb.len(), "{skeleton}");

        let rev = extract_file_revision(&skeleton, "explore.ipynb");
        let cell_id = extract_row_id(&skeleton, "explore.ipynb", "compute_metrics");
        let mut snap = Snapshot::open(&ws, "notebooks/explore.ipynb").unwrap();
        snap.index("notebooks/explore.ipynb").unwrap();
        let span = snap
            .resolve(&format!("{rev}#{cell_id}"), None, false)
            .unwrap();
        let cell_json: serde_json::Value = serde_json::from_str(&snap.text[span]).unwrap();
        assert_eq!(cell_json["execution_count"], 1);
    }

    #[test]
    fn terragrunt_and_terraform_lock_hcl_use_config_outline_while_tf_uses_grammar_hcl() {
        let tg = concat!(
            "include \"root\" {\n",
            "  path = find_in_parent_folders()\n",
            "}\n\n",
            "dependency \"vpc\" {\n",
            "  config_path = \"../vpc\"\n",
            "}\n\n",
            "inputs = {\n",
            "  env = \"prod\"\n",
            "  replicas = 3\n",
            "}\n",
        );
        let mut tg_snap = Snapshot::from_text("envs/prod/app/terragrunt.hcl", tg.to_owned());
        tg_snap.index("envs/prod/app/terragrunt.hcl").unwrap();
        assert_eq!(tg_snap.grammar, None);
        let tg_out = tg_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            tg_out.contains("include include.root")
                && tg_out.contains("path = find_in_parent_folders()"),
            "{tg_out}"
        );
        assert!(
            tg_out.contains("dependency dependency.vpc")
                && tg_out.contains("config_path = \"../vpc\""),
            "{tg_out}"
        );
        assert!(tg_out.contains("attr inputs"), "{tg_out}");
        let inputs_idx = tg_snap
            .entries
            .iter()
            .position(|e| e.kind == "attr" && e.name == "inputs")
            .expect("inputs attr entry");
        let inputs_span = tg_snap
            .resolve(
                &format!("{}#{}", tg_snap.revision, inputs_idx + 1),
                None,
                false,
            )
            .unwrap();
        assert_eq!(
            &tg_snap.text[inputs_span],
            "inputs = {\n  env = \"prod\"\n  replicas = 3\n}\n"
        );

        let lock = concat!(
            "provider \"registry.terraform.io/hashicorp/aws\" {\n",
            "  version     = \"5.40.0\"\n",
            "  constraints = \"~> 5.0\"\n",
            "}\n\n",
            "provider \"registry.terraform.io/hashicorp/random\" {\n",
            "  version = \"3.6.0\"\n",
            "}\n",
        );
        let mut lock_snap = Snapshot::from_text(".terraform.lock.hcl", lock.to_owned());
        lock_snap.index(".terraform.lock.hcl").unwrap();
        assert_eq!(lock_snap.grammar, None);
        let lock_out = lock_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            lock_out.contains("provider provider.registry.terraform.io/hashicorp/aws")
                || lock_out.contains("provider registry.terraform.io/hashicorp/aws"),
            "{lock_out}"
        );
        assert!(lock_out.contains("5.40.0"), "{lock_out}");
        assert!(lock_out.contains("3.6.0"), "{lock_out}");

        // Plain Terraform `.tf` stays on tree-sitter `Grammar::Hcl`.
        let tf = "resource \"aws_s3_bucket\" \"logs\" {\n  bucket = \"my-logs\"\n}\n";
        let mut tf_snap = Snapshot::from_text("main.tf", tf.to_owned());
        tf_snap.index("main.tf").unwrap();
        assert_eq!(
            tf_snap.grammar,
            Some(justless_syntax::polyglot::Grammar::Hcl)
        );
        assert!(
            tf_snap
                .entries
                .iter()
                .any(|e| e.kind == "resource" && e.name == "aws_s3_bucket.logs")
        );
    }

    #[test]
    fn edit_hardening_stale_revision_overlap_crlf_and_no_trailing_lf() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let edit_cmd = commands()
            .into_iter()
            .find(|cmd| cmd.get_name() == "edit")
            .unwrap();

        let run_edit_file = |file: &str, args: &[&str], payload: &str| -> Result<()> {
            let tmp_in = dir.path().join(".edit_payload.tmp");
            fs::write(&tmp_in, payload).unwrap();
            let mut argv = vec!["edit", file, "--replacement-file", tmp_in.to_str().unwrap()];
            argv.extend_from_slice(args);
            let matches = edit_cmd.clone().try_get_matches_from(argv).unwrap();
            let snap = Snapshot::open(&ws, file)?;
            edit(&ws, file, snap, &matches)
        };

        // 1. Stale revision gives actionable guidance with current rev and NEVER leaks raw file.
        let secret_body = "pub fn hidden_impl() { let secret_marker = 987654321; }\n";
        fs::write(dir.path().join("lib.rs"), secret_body).unwrap();
        let snap = Snapshot::open(&ws, "lib.rs").unwrap();
        let cur_rev = snap.revision.clone();
        let stale_err = run_edit_file(
            "lib.rs",
            &["L1", "--revision", "000000000000000000000000"],
            "pub fn replaced() {}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(stale_err.contains("stale revision"), "{stale_err}");
        assert!(stale_err.contains(&cur_rev), "{stale_err}");
        assert!(stale_err.contains("read lib.rs --outline"), "{stale_err}");
        assert!(
            !stale_err.contains("secret_marker"),
            "stale error must not print raw file contents: {stale_err}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            secret_body
        );

        // 2. Multi-edit same-file overlap & syntax error reject whole batch atomically.
        let mod_src = "mod a {\n    pub fn inside() -> u8 {\n        1\n    }\n}\npub fn tail() -> u8 {\n    2\n}\n";
        fs::write(dir.path().join("mod.rs"), mod_src).unwrap();
        let mod_rev = Snapshot::open(&ws, "mod.rs").unwrap().revision;
        let overlap_json = serde_json::json!([
            {"selector": "a", "replacement": "mod a {}"},
            {"selector": "a::inside", "replacement": "pub fn inside() -> u8 { 9 }"}
        ])
        .to_string();
        let overlap_err = run_edit_file(
            "mod.rs",
            &["--batch", "--revision", &mod_rev],
            &overlap_json,
        )
        .unwrap_err()
        .to_string();
        assert!(
            overlap_err.contains("overlapping edits")
                && overlap_err.contains("`a`")
                && overlap_err.contains("`a::inside`")
                && overlap_err.contains("batch rejected"),
            "{overlap_err}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("mod.rs")).unwrap(),
            mod_src
        );

        // Same-offset duplicate `--before` insertions reject the batch cleanly.
        let dup_ins_json = serde_json::json!([
            {"selector": "L1", "mode": "before", "replacement": "// first\n"},
            {"selector": "L1", "mode": "before", "replacement": "// second\n"}
        ])
        .to_string();
        assert!(
            run_edit_file(
                "mod.rs",
                &["--batch", "--revision", &mod_rev],
                &dup_ins_json
            )
            .unwrap_err()
            .to_string()
            .contains("overlapping edits")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("mod.rs")).unwrap(),
            mod_src
        );

        // One broken edit in a 2-edit batch leaves the entire file untouched on disk.
        let bad_batch_json = serde_json::json!([
            {"selector": "a::inside", "replacement": "pub fn inside() -> u8 { 42 }"},
            {"selector": "tail", "replacement": "pub fn tail( -> u8 {"}
        ])
        .to_string();
        assert!(
            run_edit_file(
                "mod.rs",
                &["--batch", "--revision", &mod_rev],
                &bad_batch_json
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("mod.rs")).unwrap(),
            mod_src
        );

        // 3. A partial edit on a CRLF file writes the replacement verbatim and
        //    leaves the rest of the file's CRLF bytes alone.
        let crlf_src =
            "pub fn first() -> u8 {\r\n    1\r\n}\r\npub fn second() -> u8 {\r\n    2\r\n}\r\n";
        fs::write(dir.path().join("win.rs"), crlf_src).unwrap();
        let win_rev = Snapshot::open(&ws, "win.rs").unwrap().revision;
        run_edit_file(
            "win.rs",
            &["first", "--revision", &win_rev],
            "pub fn first() -> u8 {\r\n    10\r\n}",
        )
        .unwrap();
        let win_after = fs::read_to_string(dir.path().join("win.rs")).unwrap();
        assert_eq!(
            win_after,
            "pub fn first() -> u8 {\r\n    10\r\n}\r\npub fn second() -> u8 {\r\n    2\r\n}\r\n"
        );
        // An LF replacement keeps its own LF bytes; only its span changes.
        let win_rev = Snapshot::open(&ws, "win.rs").unwrap().revision;
        run_edit_file(
            "win.rs",
            &["second", "--revision", &win_rev],
            "pub fn second() -> u8 {\n    20\n}",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("win.rs")).unwrap(),
            "pub fn first() -> u8 {\r\n    10\r\n}\r\npub fn second() -> u8 {\n    20\n}\r\n"
        );

        // 4. CRLF file WITHOUT trailing newline: replace last fn keeps no-trailing-LF, and `--after` uses `\r\n`.
        let crlf_no_eof = "pub fn one() -> u8 { 1 }\r\npub fn two() -> u8 { 2 }";
        fs::write(dir.path().join("no_eof_crlf.rs"), crlf_no_eof).unwrap();
        let rev1 = Snapshot::open(&ws, "no_eof_crlf.rs").unwrap().revision;
        run_edit_file(
            "no_eof_crlf.rs",
            &["two", "--revision", &rev1],
            "pub fn two() -> u8 {\r\n    22\r\n}",
        )
        .unwrap();
        let after_rep = fs::read_to_string(dir.path().join("no_eof_crlf.rs")).unwrap();
        assert_eq!(
            after_rep,
            "pub fn one() -> u8 { 1 }\r\npub fn two() -> u8 {\r\n    22\r\n}"
        );
        assert!(!after_rep.ends_with('\n'));

        let rev2 = Snapshot::open(&ws, "no_eof_crlf.rs").unwrap().revision;
        run_edit_file(
            "no_eof_crlf.rs",
            &["two", "--after", "--revision", &rev2],
            "pub fn three() -> u8 { 3 }",
        )
        .unwrap();
        let after_ins = fs::read_to_string(dir.path().join("no_eof_crlf.rs")).unwrap();
        assert_eq!(
            after_ins,
            "pub fn one() -> u8 { 1 }\r\npub fn two() -> u8 {\r\n    22\r\n}\r\npub fn three() -> u8 { 3 }"
        );

        // 5. LF file WITHOUT trailing newline stays pure LF and preserves no-trailing-LF.
        let lf_no_eof = "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }";
        fs::write(dir.path().join("no_eof_lf.rs"), lf_no_eof).unwrap();
        let lf_rev = Snapshot::open(&ws, "no_eof_lf.rs").unwrap().revision;
        run_edit_file(
            "no_eof_lf.rs",
            &["beta", "--after", "--revision", &lf_rev],
            "pub fn gamma() -> u8 { 3 }",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("no_eof_lf.rs")).unwrap(),
            "pub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\npub fn gamma() -> u8 { 3 }"
        );
    }

    #[test]
    fn read_cli_kind_filter_alias_and_skeleton_kind_filtering() {
        let read_cmd = commands()
            .into_iter()
            .find(|cmd| cmd.get_name() == "read")
            .unwrap();

        // `--filter` aliases `--match`, and `--kind` parses cleanly.
        let m = read_cmd
            .clone()
            .try_get_matches_from([
                "read",
                "api/openapi.yaml",
                "--outline",
                "--filter",
                "orders",
                "--kind",
                "operation|schema",
            ])
            .unwrap();
        assert_eq!(m.value_of("match"), Some("orders"));
        assert_eq!(m.value_of("kind"), Some("operation|schema"));

        // `--kind` conflicts with `--shell-range`.
        assert!(
            read_cmd
                .try_get_matches_from([
                    "read",
                    "a.rs",
                    "--shell-range",
                    "1-10",
                    "--kind",
                    "function"
                ])
                .is_err()
        );

        // Directory skeleton filters cleanly by `--kind` in both text and JSON modes.
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("api");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            sub.join("openapi.yaml"),
            concat!(
                "openapi: 3.1.0\n",
                "paths:\n",
                "  /api/orders:\n",
                "    get:\n",
                "      operationId: listOrders\n",
                "components:\n",
                "  schemas:\n",
                "    Order:\n",
                "      type: object\n",
            ),
        )
        .unwrap();
        fs::write(
            sub.join("schema.sql"),
            "CREATE TABLE orders (id BIGINT PRIMARY KEY);\nCREATE INDEX idx_orders ON orders (id);\n",
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let target = resolve_read_target(&ws, "api", false).unwrap();
        let kind_opts = SkeletonOptions {
            kind: "operation|index",
            ..default_skeleton_opts(4096)
        };
        let text_out = String::from_utf8(
            build_skeleton_output(&ws, std::slice::from_ref(&target), &kind_opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(text_out.contains("kind \"operation|index\""), "{text_out}");
        assert!(
            text_out.contains("operation GET /api/orders (listOrders)"),
            "{text_out}"
        );
        assert!(text_out.contains("index idx_orders"), "{text_out}");
        assert!(!text_out.contains("schema Order"), "{text_out}");
        assert!(!text_out.contains("table orders"), "{text_out}");

        let json_opts = SkeletonOptions {
            kind: "operation|index",
            json_mode: true,
            ..default_skeleton_opts(4096)
        };
        let parsed: serde_json::Value = serde_json::from_slice(
            &build_skeleton_output(&ws, &[target], &json_opts, None)
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert_eq!(parsed["kind"], "operation|index");
        assert_eq!(parsed["shown_files"], 2);
    }

    #[test]
    fn edit_batch_disjoint_after_replace_crlf_no_eof_and_batch_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let edit_cmd = commands()
            .into_iter()
            .find(|cmd| cmd.get_name() == "edit")
            .unwrap();

        let run_edit_file = |file: &str, args: &[&str], payload: &str| -> Result<()> {
            let tmp_in = dir.path().join(".edit_batch_payload.tmp");
            fs::write(&tmp_in, payload).unwrap();
            let mut argv = vec!["edit", file, "--replacement-file", tmp_in.to_str().unwrap()];
            argv.extend_from_slice(args);
            let matches = edit_cmd.clone().try_get_matches_from(argv).unwrap();
            let snap = Snapshot::open(&ws, file)?;
            edit(&ws, file, snap, &matches)
        };

        // 1. Multi-hunk same-file batch on pure-CRLF file WITHOUT trailing newline:
        //    reverse-ordered JSON with `after L1`, `replace L2`, and `after L2` (EOF)
        //    preserves pure CRLF and missing trailing newline cleanly.
        let crlf_no_eof = "pub fn a() -> u8 { 1 }\r\npub fn b() -> u8 { 2 }";
        fs::write(dir.path().join("batch_win.rs"), crlf_no_eof).unwrap();
        let snap = Snapshot::open(&ws, "batch_win.rs").unwrap();
        let rev = snap.revision.clone();

        // Exact-byte expansion on CRLF + no-trailing-LF preserves verbatim bytes.
        let expanded = prepare_expand(&ws, "batch_win.rs", "L1-L2", None, true).unwrap();
        assert_eq!(
            &expanded.source.text[expanded.spans[0].span.clone()],
            crlf_no_eof
        );

        let batch_payload = serde_json::json!([
            {"selector": "L2", "mode": "after", "replacement": "pub fn c() -> u8 {\r\n    3\r\n}"},
            {"selector": "L2", "mode": "replace", "replacement": "pub fn b() -> u8 {\r\n    20\r\n}"},
            {"selector": "L1", "mode": "after", "replacement": "pub fn mid() -> u8 { 10 }\r\n"}
        ])
        .to_string();
        run_edit_file(
            "batch_win.rs",
            &["--batch", "--revision", &rev],
            &batch_payload,
        )
        .unwrap();
        let after = fs::read_to_string(dir.path().join("batch_win.rs")).unwrap();
        assert_eq!(
            after,
            concat!(
                "pub fn a() -> u8 { 1 }\r\n",
                "pub fn mid() -> u8 { 10 }\r\n",
                "pub fn b() -> u8 {\r\n    20\r\n}\r\n",
                "pub fn c() -> u8 {\r\n    3\r\n}",
            )
        );
        assert!(!after.ends_with('\n'));

        // 2. Stale embedded revision on batch edit #2 rejects the whole batch with index + guidance.
        let cur_rev = Snapshot::open(&ws, "batch_win.rs").unwrap().revision;
        let stale_batch = serde_json::json!([
            {"selector": format!("{cur_rev}#L1"), "replacement": "pub fn a() -> u8 { 9 }\n"},
            {"selector": "000000000000000000000000#L2", "replacement": "pub fn mid() -> u8 { 9 }\n"}
        ])
        .to_string();
        let stale_err = run_edit_file("batch_win.rs", &["--batch"], &stale_batch)
            .unwrap_err()
            .to_string();
        assert!(
            stale_err.contains("batch edit #2")
                && stale_err.contains("stale revision")
                && stale_err.contains(&cur_rev)
                && stale_err.contains("read batch_win.rs --outline"),
            "{stale_err}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("batch_win.rs")).unwrap(),
            after
        );

        // 3. Same-offset `after L1` + `before L2` and `before L2` + `replace L2` reject cleanly
        //    with clear mode/line diagnostics and leave file untouched.
        let collide_ins = serde_json::json!([
            {"selector": "L1", "mode": "after", "replacement": "// a\n"},
            {"selector": "L2", "mode": "before", "replacement": "// b\n"}
        ])
        .to_string();
        let ins_err = run_edit_file(
            "batch_win.rs",
            &["--batch", "--revision", &cur_rev],
            &collide_ins,
        )
        .unwrap_err()
        .to_string();
        assert!(
            ins_err.contains("overlapping edits")
                && ins_err.contains("(after, L2)")
                && ins_err.contains("(before, L2)")
                && ins_err.contains("batch rejected"),
            "{ins_err}"
        );

        let before_plus_replace = serde_json::json!([
            {"selector": "L2", "mode": "before", "replacement": "// before\n"},
            {"selector": "L2", "mode": "replace", "replacement": "pub fn mid() -> u8 { 99 }\n"}
        ])
        .to_string();
        let br_err = run_edit_file(
            "batch_win.rs",
            &["--batch", "--revision", &cur_rev],
            &before_plus_replace,
        )
        .unwrap_err()
        .to_string();
        assert!(
            br_err.contains("overlapping edits")
                && br_err.contains("(before, L2)")
                && br_err.contains("batch rejected"),
            "{br_err}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("batch_win.rs")).unwrap(),
            after
        );
    }

    #[test]
    fn reserved_paths_rejected_in_edit_read_and_expand() {
        // 1. Direct component checks (case-insensitive, `/` and `\`).
        for blocked in [
            ".git",
            ".git/config",
            "vendor/.GIT/HEAD",
            r"sub\.git\hooks\pre-commit",
            ".justless",
            ".justless/setup.json",
            ".justless/runs/r1/stdout",
            r"sub\.JUSTLESS\runs\r1\stdout",
        ] {
            assert!(
                reject_reserved_path(blocked, false).is_err(),
                "edit must reject {blocked}"
            );
        }
        for blocked_read in [
            ".justless",
            ".justless/runs/r1/stdout",
            r"sub\.JUSTLESS\state.json",
        ] {
            assert!(
                reject_reserved_path(blocked_read, true).is_err(),
                "read/expand must reject {blocked_read}"
            );
        }
        for allowed in [
            ".justless.toml",
            ".justlessignore",
            ".gitignore",
            ".github/workflows/ci.yml",
            "src/lib.rs",
        ] {
            assert!(
                reject_reserved_path(allowed, false).is_ok(),
                "edit must allow {allowed}"
            );
            assert!(
                reject_reserved_path(allowed, true).is_ok(),
                "read/expand must allow {allowed}"
            );
        }
        assert!(reject_reserved_path(".git/config", true).is_ok());

        // 2. End-to-end `source::run` + direct `edit()` + `prepare_expand` containment.
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_clean(dir.path()).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".justless/runs/r1")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let git_cfg = "[core]\n\tbare = false\n";
        let setup_json = "{\"version\":1}\n";
        let run_stdout = "archived log line\n";
        fs::write(root.join(".git/config"), git_cfg).unwrap();
        fs::write(root.join(".justless/setup.json"), setup_json).unwrap();
        fs::write(root.join(".justless/runs/r1/stdout"), run_stdout).unwrap();
        fs::write(root.join(".justless.toml"), "max_file_bytes = 65536\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ok() -> u8 { 1 }\n").unwrap();

        let ws = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let repl_path = root.join("replacement.txt");
        fs::write(&repl_path, "overwritten\n").unwrap();
        let repl = repl_path.to_str().unwrap();

        let run_sub = |sub_name: &str, argv: &[&str]| -> Result<()> {
            let cmd = commands()
                .into_iter()
                .find(|c| c.get_name() == sub_name)
                .unwrap();
            let matches = cmd.get_matches_from(argv);
            run(&ws, sub_name, &matches, true)
        };

        // `edit` via `run()` rejects both `.git/` and `.justless/` before Snapshot::open.
        for target in [".git/config", "./.git/config", ".justless/setup.json"] {
            let err = run_sub("edit", &["edit", target, "L1", "--replacement-file", repl])
                .expect_err("edit via run must reject reserved path")
                .to_string();
            assert!(err.contains("reserved"), "{target}: {err}");
        }

        // Direct `edit()` rejects both `.git/` and `.justless/` at function entry.
        for target in [".git/config", ".justless/setup.json"] {
            let snap = Snapshot::open(&ws, target).unwrap();
            let edit_cmd = commands()
                .into_iter()
                .find(|c| c.get_name() == "edit")
                .unwrap();
            let matches =
                edit_cmd.get_matches_from(["edit", target, "L1", "--replacement-file", repl]);
            let err = edit(&ws, target, snap, &matches)
                .expect_err("direct edit() must reject reserved path")
                .to_string();
            assert!(err.contains("reserved"), "{target}: {err}");
        }

        // `read` and `expand` reject `.justless/` files and directories.
        for target in [
            ".justless/runs/r1/stdout",
            "./.justless/runs/r1/stdout",
            ".justless",
        ] {
            let err = resolve_read_target(&ws, target, true)
                .expect_err("read target must reject reserved path")
                .to_string();
            assert!(err.contains("reserved"), "{target}: {err}");
            let run_err = run_sub("read", &["read", target])
                .expect_err("read via run must reject reserved path")
                .to_string();
            assert!(run_err.contains("reserved"), "{target}: {run_err}");
        }
        for target in [".justless/runs/r1/stdout", "./.justless/runs/r1/stdout"] {
            let exp_err = prepare_expand(&ws, target, "L1", None, true)
                .err()
                .unwrap_or_else(|| panic!("prepare_expand must reject {target}"))
                .to_string();
            assert!(exp_err.contains("reserved"), "{target}: {exp_err}");
            let run_err = run_sub("expand", &["expand", target, "L1"])
                .expect_err("expand via run must reject reserved path")
                .to_string();
            assert!(run_err.contains("reserved"), "{target}: {run_err}");
        }

        // Benign `.justless.toml` and `src/lib.rs` still resolve cleanly.
        assert!(resolve_read_target(&ws, ".justless.toml", true).is_ok());
        assert!(prepare_expand(&ws, ".justless.toml", "L1", None, true).is_ok());
        assert!(resolve_read_target(&ws, "src/lib.rs", true).is_ok());

        // Reserved files remain completely untouched on disk.
        assert_eq!(
            fs::read_to_string(root.join(".git/config")).unwrap(),
            git_cfg
        );
        assert_eq!(
            fs::read_to_string(root.join(".justless/setup.json")).unwrap(),
            setup_json
        );
        assert_eq!(
            fs::read_to_string(root.join(".justless/runs/r1/stdout")).unwrap(),
            run_stdout
        );
    }

    #[test]
    fn normalize_windows_verbatim_path_strips_safe_prefixes() {
        assert_eq!(
            normalize_windows_verbatim_path(PathBuf::from(r"\\?\C:\Users\dev\repo")),
            PathBuf::from(r"C:\Users\dev\repo")
        );
        assert_eq!(
            normalize_windows_verbatim_path(PathBuf::from(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            normalize_windows_verbatim_path(PathBuf::from(r"\\?\Volume{1234}\repo")),
            PathBuf::from(r"\\?\Volume{1234}\repo")
        );
        assert_eq!(
            normalize_windows_verbatim_path(PathBuf::from("/tmp/repo")),
            PathBuf::from("/tmp/repo")
        );
    }
}
