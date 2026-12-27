//! `justless review`: a budget-bounded blast-radius PR / branch review pack.
//!
//! Combines Git diff analysis (folding lockfiles, generated artifacts, pure
//! renames and whitespace-only hunks), the incremental symbol & cross-language
//! graph, lightweight centrality/community bridge detection, reverse blast-radius
//! walking and per-symbol test reachability into one deterministic, strictly
//! budgeted review dossier.

use justless_core::git_paths::{diff_git_paths, git_header_path};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, ensure};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Map, Value, json};

use crate::cargo_cmd::{
    CargoWorkspaceInfo, cargo_test_cmd, clip_name, format_cargo_command, is_valid_ident, quote,
};
use crate::context::{
    Report, Since, edge_relationship, is_trait_dispatch_edge, parent_rust_trait, rust_trait_methods,
};
use crate::impact::{
    DartGraph, Dependent, Family, JsGraph, RubyGraph, TypeGraph, Walk, config_reference,
    dart_convention_tests, defs_at_line, deno_convention_tests, file_dir, file_name,
    is_any_test_file, is_dart_test_path, is_flutter_pubspec, is_js_file, is_polyglot_test_file,
    is_shared_dart_helper, is_shared_js_config_or_setup, is_shared_ruby_helper, join_rel,
    resolve_external_trait_impl_target, rspec_subject_tests, strip_root, walk_with_external_traits,
};
use crate::index::{Definition, Edge, Fingerprint, Index, Removed, nul_paths};
use crate::map::{FileIndex, Section, language, lpa_communities, name, node, plural};
use justless_core::workspace::{Location, Settings, Workspace, display_path};
use justless_reports::lockdiff::{
    SVG_FOLD_CHANGED_LINES, is_generated_path, is_lockfile_path, is_svg_path,
};
use justless_syntax::idl_graph::{self, IdlLanguage};
use justless_syntax::polyglot::{Grammar, Parsers};
use justless_syntax::rust_syntax::Kind;

/// Default blast-radius hop limit.
const DEFAULT_DEPTH: &str = "2";
/// Maximum allowed `--depth`.
const MAX_DEPTH: usize = 5;
/// Exact byte length of `Report::CLIPPED` (`"[context budget reached]\n"`).
const RESERVE: usize = 25;
/// Maximum test filters per suggested runner command.
const FILTERS: usize = 8;
/// Maximum symbol name bytes in compact lines.
const NAME_BYTES: usize = 80;
/// Full-coverage near-hop depth walked for every changed symbol.
const TEST_WALK_NEAR: usize = 4;
/// Maximum hops `review` walks from a changed symbol to find reaching tests
/// before reporting a coverage gap.
const TEST_WALK: usize = 16;
/// Maximum visited nodes per changed symbol during test-reachability BFS.
const TEST_WALK_MAX_VISITED: usize = 1024;
/// Per-node incoming fan-out cap during test-reachability BFS.
const TEST_WALK_FAN_OUT: usize = 256;

fn review_label(definition: &Definition) -> String {
    if definition.kind == "file" {
        return format!("{} [file]", definition.location);
    }
    let kind = if definition.test {
        "test"
    } else {
        &definition.kind
    };
    format!(
        "{} [{}] {}",
        clip_name(name(definition), NAME_BYTES),
        kind,
        definition.location
    )
}

pub fn command() -> Command<'static> {
    Command::new("review")
        .about("Build a budget-bounded blast-radius review pack for Git changes or a branch")
        .arg(justless_core::cli_args::base_arg())
        .arg(
            Arg::new("staged")
                .long("staged")
                .conflicts_with("base")
                .help("Review staged changes against HEAD"),
        )
        .arg(justless_core::cli_args::number(
            "depth",
            DEFAULT_DEPTH,
            "Blast-radius dependency hops to follow (1..=5)",
        ))
        .arg(
            justless_core::cli_args::budget()
                .alias("max-bytes")
                .help("Maximum review pack UTF-8 bytes (default 4096)"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print the structured review dossier as JSON"),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let budget = review_budget(workspace, matches)?;
    let depth = justless_core::cli_args::read_num(matches, "depth", 1)?;
    ensure!(
        depth <= MAX_DEPTH,
        "--depth must be between 1 and {MAX_DEPTH}"
    );
    let since = Since::resolve(
        workspace,
        matches.is_present("staged"),
        matches.value_of("base"),
    )?;
    let index = Index::open(workspace)?;
    run_with_index(
        workspace,
        &index,
        &since,
        depth,
        budget,
        matches.is_present("json"),
    )
}

pub fn run_with_index(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    depth: usize,
    budget: usize,
    as_json: bool,
) -> Result<()> {
    let (output, files) =
        render_review_with_files(workspace, index, since, depth, budget, as_json)?;
    io::stdout().lock().write_all(output.as_bytes())?;
    justless_state::history::record_graph_files(
        workspace,
        "review",
        output.len() as u64,
        files.iter().map(String::as_str),
    );
    Ok(())
}

fn review_budget(workspace: &Workspace, matches: &ArgMatches) -> Result<usize> {
    if matches.is_present("budget") {
        justless_core::cli_args::read_num(matches, "budget", 128)
    } else {
        let settings = workspace.settings()?;
        let default = Settings::default();
        if settings.context_budget != default.context_budget {
            Ok(settings.context_budget)
        } else {
            Ok(settings.max_output_bytes)
        }
    }
}

// ---------------------------------------------------------------------------
// File categorization & Git diff parsing

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FileCategory {
    Source,
    Test,
    Generated,
    Other,
}

impl FileCategory {
    fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Test => "test",
            Self::Generated => "generated",
            Self::Other => "other",
        }
    }
}

fn is_idl_file(index: &Index, file: &str) -> bool {
    index.idl_language(file).is_some()
}

fn is_schema_file(index: &Index, file: &str) -> bool {
    is_idl_file(index, file) || Grammar::for_file(file) == Some(Grammar::Sql)
}

fn is_review_test_file(file: &str) -> bool {
    is_any_test_file(file) || is_polyglot_test_file(file) || is_dart_test_path(file)
}

fn classify_file(index: &Index, path: &str, churn: usize) -> FileCategory {
    if is_lockfile_path(path)
        || is_generated_path(path)
        || (is_svg_path(path) && churn > SVG_FOLD_CHANGED_LINES)
    {
        FileCategory::Generated
    } else if is_schema_file(index, path) {
        FileCategory::Source
    } else if is_review_test_file(path) {
        FileCategory::Test
    } else if language(path).is_some() || index.grammar(path).is_some() {
        FileCategory::Source
    } else {
        FileCategory::Other
    }
}

#[derive(Clone, Debug)]
struct ParsedHunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    deleted: usize,
    added_lines: Vec<usize>,
    rem_lines: Vec<String>,
    has_block_comment_open: bool,
    deleted_after: usize,
    whitespace_only: bool,
    context_hint: Option<String>,
}

impl ParsedHunk {
    fn new_range(&self) -> Option<(usize, usize)> {
        if self.new_count == 0 {
            None
        } else {
            let start = self.new_start.max(1);
            Some((start, start + self.new_count - 1))
        }
    }
}

#[derive(Clone, Debug)]
struct FileDiff {
    path: String,
    old_path: Option<String>,
    similarity: Option<usize>,
    new_file: bool,
    deleted_file: bool,
    untracked: bool,
    binary: bool,
    mode_change: bool,
    added: usize,
    deleted: usize,
    semantic_added: usize,
    semantic_deleted: usize,
    whitespace_hunks: usize,
    hunks: Vec<ParsedHunk>,
}

impl FileDiff {
    fn is_pure_rename(&self) -> bool {
        self.old_path.is_some()
            && self.similarity == Some(100)
            && self.hunks.is_empty()
            && self.added == 0
            && self.deleted == 0
            && !self.mode_change
    }

    fn is_whitespace_only(&self) -> bool {
        !self.hunks.is_empty()
            && self.whitespace_hunks == self.hunks.len()
            && !self.new_file
            && !self.deleted_file
            && !self.mode_change
            && self.old_path.is_none()
    }

    fn semantic_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges: Vec<(usize, usize)> = self
            .hunks
            .iter()
            .filter(|h| !h.whitespace_only)
            .filter_map(ParsedHunk::new_range)
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && start <= last.1 + 1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
    }
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

use justless_core::view_util::{is_indent_significant_path, is_ws_only_block};

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize, Option<String>)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, tail) = rest.split_once(" @@")?;
    let (old_part, new_part) = ranges.split_once(" +")?;
    let parse_span = |s: &str| -> Option<(usize, usize)> {
        if let Some((a, b)) = s.split_once(',') {
            Some((a.parse().ok()?, b.parse().ok()?))
        } else {
            Some((s.parse().ok()?, 1))
        }
    };
    let (old_start, old_count) = parse_span(old_part)?;
    let (new_start, new_count) = parse_span(new_part)?;
    let hint = tail.trim();
    let context_hint = (!hint.is_empty()).then(|| hint.to_owned());
    Some((old_start, old_count, new_start, new_count, context_hint))
}

fn collect_diff(workspace: &Workspace, since: &Since) -> Result<Vec<FileDiff>> {
    let base_args = [
        "-c",
        "core.quotepath=false",
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        // Plain headers with fixed prefixes and a submodule as one file, whatever
        // `diff.noprefix`, `diff.mnemonicPrefix`, `color.diff` or `diff.submodule`
        // say, so every changed file parses.
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-color",
        "--submodule=short",
        "-M",
        "--unified=0",
    ];
    let run_diff = |rev_flag: &str| -> Result<std::process::Output> {
        let mut args = Vec::with_capacity(base_args.len() + 3);
        args.extend_from_slice(&base_args);
        args.push(rev_flag);
        args.extend(["--", "."]);
        workspace.git(&args)
    };

    let output = match since {
        Since::Staged => run_diff("--cached")?,
        Since::Base { commit, .. } => run_diff(commit.as_str())?,
        Since::Head => {
            let out = run_diff("HEAD")?;
            if out.status.success() {
                out
            } else {
                // Distinguish unborn HEAD (no commits yet) from non-Git directory.
                let inside = workspace.git(&["rev-parse", "--is-inside-work-tree"])?;
                ensure!(
                    inside.status.success() && inside.stdout.starts_with(b"true"),
                    "review needs a Git repository: {}",
                    first_line(&inside.stderr)
                );
                let head_exists = workspace
                    .git(&["rev-parse", "--verify", "--quiet", "HEAD"])?
                    .status
                    .success();
                if !head_exists {
                    run_diff("--cached")?
                } else {
                    out
                }
            }
        }
    };
    if !output.status.success() {
        let inside = workspace.git(&["rev-parse", "--is-inside-work-tree"])?;
        ensure!(
            inside.status.success() && inside.stdout.starts_with(b"true"),
            "review needs a Git repository: {}",
            first_line(&inside.stderr)
        );
        anyhow::bail!("git diff failed: {}", first_line(&output.stderr));
    }
    let patch = String::from_utf8_lossy(&output.stdout);
    let mut files = parse_unified_diff(&patch);

    // On unborn HEAD with Since::Head, also pick up unstaged edits over staged files
    // and untracked files. For normal Head / Base, pick up untracked files.
    if !matches!(since, Since::Staged) {
        let mut seen: HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
        let max_file_bytes = workspace.settings()?.max_file_bytes;
        let ls = workspace.git(&[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ])?;
        ensure!(
            ls.status.success(),
            "git ls-files failed: {}",
            first_line(&ls.stderr)
        );
        for rel in nul_paths(&ls.stdout) {
            if !seen.insert(rel.to_owned()) {
                continue;
            }
            let Some(Untracked {
                binary,
                lines: line_count,
                bytes,
            }) = untracked_shape(&workspace.root.join(rel))
            else {
                continue;
            };
            let hunks = if !binary && line_count > 0 {
                vec![ParsedHunk {
                    old_start: 0,
                    old_count: 0,
                    new_start: 1,
                    new_count: line_count,
                    deleted: 0,
                    // Lines map to indexed symbols, and the index holds no file
                    // over `max_file_bytes`, so a larger file keeps only its count.
                    added_lines: if bytes <= max_file_bytes {
                        (1..=line_count).collect()
                    } else {
                        Vec::new()
                    },
                    rem_lines: Vec::new(),
                    has_block_comment_open: false,
                    deleted_after: 0,
                    whitespace_only: false,
                    context_hint: None,
                }]
            } else {
                Vec::new()
            };
            files.push(FileDiff {
                path: rel.to_owned(),
                old_path: None,
                similarity: None,
                new_file: true,
                deleted_file: false,
                untracked: true,
                binary,
                mode_change: false,
                added: line_count,
                deleted: 0,
                semantic_added: line_count,
                semantic_deleted: 0,
                whitespace_hunks: 0,
                hunks,
            });
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// What Git's diff shows for an untracked path.
struct Untracked {
    binary: bool,
    lines: usize,
    bytes: u64,
}

/// Reads an untracked path in bounded memory and without following a symlink.
/// A symlink is one line, its target, as Git stores it. A regular file is
/// binary when its first 8 KiB hold a NUL byte; otherwise its lines are counted
/// as `str::lines` counts them, within the length it had when opened. Anything
/// else, such as a named pipe, is left out.
fn untracked_shape(path: &Path) -> Option<Untracked> {
    use std::io::{BufRead, Read};
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        return Some(Untracked {
            binary: false,
            lines: 1,
            bytes: target.as_os_str().len() as u64,
        });
    }
    let file = justless_core::text::open_regular_nofollow(path).ok()?;
    let bytes = file.metadata().ok()?.len();
    let mut reader = io::BufReader::with_capacity(64 << 10, file.take(bytes));
    let (mut lines, mut seen, mut last) = (0, 0usize, b'\n');
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let Some(&end) = chunk.last() else {
            break;
        };
        if seen < 8192 && chunk[..chunk.len().min(8192 - seen)].contains(&0) {
            return Some(Untracked {
                binary: true,
                lines: 0,
                bytes,
            });
        }
        lines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        (seen, last) = (seen.saturating_add(chunk.len()), end);
        let used = chunk.len();
        reader.consume(used);
    }
    Some(Untracked {
        binary: false,
        lines: lines + usize::from(last != b'\n'),
        bytes,
    })
}

fn parse_unified_diff(patch: &str) -> Vec<FileDiff> {
    struct ActiveHunk {
        old_start: usize,
        old_count: usize,
        new_start: usize,
        new_count: usize,
        added: usize,
        deleted: usize,
        next_new_line: usize,
        added_lines: Vec<usize>,
        rem_lines: Vec<String>,
        add_lines: Vec<String>,
        has_block_comment_open: bool,
        saw_no_newline: bool,
        context_hint: Option<String>,
    }

    let mut files = Vec::<FileDiff>::new();
    let mut current: Option<FileDiff> = None;
    let mut hunk: Option<ActiveHunk> = None;

    let flush_hunk = |file: &mut FileDiff, active: &mut Option<ActiveHunk>| {
        let Some(h) = active.take() else {
            return;
        };
        let indent_sig = is_indent_significant_path(&file.path);
        let whitespace_only = !h.saw_no_newline
            && (h.added > 0 || h.deleted > 0)
            && is_ws_only_block(&h.rem_lines, &h.add_lines, indent_sig);
        file.added += h.added;
        file.deleted += h.deleted;
        if whitespace_only {
            file.whitespace_hunks += 1;
        } else {
            file.semantic_added += h.added;
            file.semantic_deleted += h.deleted;
        }
        file.hunks.push(ParsedHunk {
            old_start: h.old_start,
            old_count: h.old_count,
            new_start: h.new_start,
            new_count: h.new_count,
            deleted: h.deleted,
            added_lines: h.added_lines,
            rem_lines: if whitespace_only {
                Vec::new()
            } else {
                h.rem_lines
            },
            has_block_comment_open: h.has_block_comment_open,
            deleted_after: h.new_start,
            whitespace_only,
            context_hint: h.context_hint,
        });
    };

    for raw_line in patch.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((old, new)) = diff_git_paths(line) {
            if let Some(mut prev) = current.take() {
                flush_hunk(&mut prev, &mut hunk);
                files.push(prev);
            }
            let _ = old;
            current = Some(FileDiff {
                path: new,
                old_path: None,
                similarity: None,
                new_file: false,
                deleted_file: false,
                untracked: false,
                binary: false,
                mode_change: false,
                added: 0,
                deleted: 0,
                semantic_added: 0,
                semantic_deleted: 0,
                whitespace_hunks: 0,
                hunks: Vec::new(),
            });
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if let Some((old_start, old_count, new_start, new_count, hint)) = parse_hunk_header(line) {
            flush_hunk(file, &mut hunk);
            hunk = Some(ActiveHunk {
                old_start,
                old_count,
                new_start,
                new_count,
                added: 0,
                deleted: 0,
                next_new_line: new_start.max(1),
                added_lines: Vec::new(),
                rem_lines: Vec::new(),
                add_lines: Vec::new(),
                has_block_comment_open: false,
                saw_no_newline: false,
                context_hint: hint,
            });
            continue;
        }
        if let Some(active) = hunk.as_mut() {
            if let Some(added) = line.strip_prefix('+') {
                active.added += 1;
                active.added_lines.push(active.next_new_line);
                active.next_new_line += 1;
                if has_unquoted_block_comment_open(added) {
                    active.has_block_comment_open = true;
                }
                active.add_lines.push(added.to_owned());
            } else if let Some(removed) = line.strip_prefix('-') {
                active.deleted += 1;
                active.rem_lines.push(removed.to_owned());
            } else if line.starts_with("\\ ") {
                active.saw_no_newline = true;
            } else if line.starts_with(' ') {
                active.next_new_line += 1;
            }
            continue;
        }
        // File header metadata before first hunk.
        if line.starts_with("new file mode ") {
            file.new_file = true;
        } else if line.starts_with("deleted file mode ") {
            file.deleted_file = true;
        } else if line.starts_with("old mode ") || line.starts_with("new mode ") {
            file.mode_change = true;
        } else if let Some(rest) = line.strip_prefix("similarity index ") {
            if let Some(pct) = rest.strip_suffix('%') {
                file.similarity = pct.parse().ok();
            }
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.old_path = Some(git_header_path(from));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.path = git_header_path(to);
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.binary = true;
        }
    }
    if let Some(mut prev) = current.take() {
        flush_hunk(&mut prev, &mut hunk);
        files.push(prev);
    }
    files
}

// ---------------------------------------------------------------------------
// Lightweight centrality, communities & cross-community bridges

fn file_area_key(file: &str) -> (&str, Option<&str>) {
    let mut parts = file.split('/');
    let Some(first) = parts.next() else {
        return ("", None);
    };
    let Some(second) = parts.next() else {
        return ("", None);
    };
    if parts.next().is_some() {
        (first, Some(second))
    } else {
        (first, None)
    }
}

fn central(def: &Definition) -> bool {
    !def.test && !matches!(def.kind.as_str(), "file" | "module")
}

struct ReviewGraph<'a> {
    files: FileIndex<'a>,
    file_area_id: Vec<usize>,
    /// Certain (non-inferred) incoming degree, caller files and caller areas.
    in_deg: Vec<usize>,
    caller_files: Vec<usize>,
    caller_areas: Vec<usize>,
    /// Additional incoming degree, caller files and caller areas reachable only via inferred links.
    possible_in_deg: Vec<usize>,
    possible_caller_files: Vec<usize>,
    possible_caller_areas: Vec<usize>,
    is_hub: Vec<bool>,
    community_of: Vec<Option<usize>>,
    community_count: usize,
}

impl<'a> ReviewGraph<'a> {
    fn build(index: &'a Index) -> Self {
        let n = index.definitions.len();
        let files = FileIndex::new(index);
        let num_files = files.files.len();

        let mut area_ids = HashMap::<(&str, Option<&str>), usize>::new();
        let mut file_area_id = Vec::with_capacity(num_files);
        for meta in &files.files {
            let key = file_area_key(meta.path);
            let next_id = area_ids.len();
            let aid = *area_ids.entry(key).or_insert(next_id);
            file_area_id.push(aid);
        }
        let num_areas = area_ids.len().max(1);

        let mut in_deg = vec![0usize; n];
        let mut caller_files = vec![0usize; n];
        let mut caller_areas = vec![0usize; n];
        let mut possible_in_deg = vec![0usize; n];
        let mut possible_caller_files = vec![0usize; n];
        let mut possible_caller_areas = vec![0usize; n];
        let mut cert_src_scratch = Vec::<usize>::with_capacity(32);
        let mut all_src_scratch = Vec::<usize>::with_capacity(32);
        let mut cert_file_stamp = vec![0u32; num_files];
        let mut cert_area_stamp = vec![0u32; num_areas];
        let mut all_file_stamp = vec![0u32; num_files];
        let mut all_area_stamp = vec![0u32; num_areas];

        let dedup_count = |buf: &mut Vec<usize>| -> usize {
            match buf.len() {
                0 => 0,
                1 => 1,
                _ => {
                    buf.sort_unstable();
                    buf.dedup();
                    buf.len()
                }
            }
        };

        for to in 0..n {
            let target_fid = files.def_file[to];
            let stamp = (to + 1) as u32;
            cert_src_scratch.clear();
            all_src_scratch.clear();
            let mut cert_f_cnt = 0usize;
            let mut cert_a_cnt = 0usize;
            let mut all_f_cnt = 0usize;
            let mut all_a_cnt = 0usize;

            for edge in index.incoming(to) {
                if edge.from == Some(to) {
                    continue;
                }
                let (src_key, caller_fid, caller_is_test) = match edge.from {
                    Some(from) => {
                        let cfid = files.def_file[from];
                        let is_t = index.definitions[from].test
                            || files.files[cfid].is_test
                            || is_review_test_file(files.files[cfid].path);
                        (from, cfid, is_t)
                    }
                    None => {
                        let cfid = files.id_of(edge.location.file.as_str());
                        if cfid == target_fid {
                            continue;
                        }
                        (
                            n + cfid,
                            cfid,
                            files.files[cfid].is_test
                                || is_review_test_file(files.files[cfid].path),
                        )
                    }
                };
                all_src_scratch.push(src_key);
                if !edge.inferred {
                    cert_src_scratch.push(src_key);
                }
                if caller_fid != target_fid && !caller_is_test {
                    let aid = file_area_id[caller_fid];
                    if all_file_stamp[caller_fid] != stamp {
                        all_file_stamp[caller_fid] = stamp;
                        all_f_cnt += 1;
                    }
                    if all_area_stamp[aid] != stamp {
                        all_area_stamp[aid] = stamp;
                        all_a_cnt += 1;
                    }
                    if !edge.inferred {
                        if cert_file_stamp[caller_fid] != stamp {
                            cert_file_stamp[caller_fid] = stamp;
                            cert_f_cnt += 1;
                        }
                        if cert_area_stamp[aid] != stamp {
                            cert_area_stamp[aid] = stamp;
                            cert_a_cnt += 1;
                        }
                    }
                }
            }

            // A Rust `Trait::method` also has downstream concrete `impl Trait for Type`
            // implementations via outgoing trait-dispatch edges; count them as possible
            // dependents so `review --json` exposes implementor fan-out accurately.
            if parent_rust_trait(index, to).is_some() {
                for edge in index.outgoing(to) {
                    if !is_trait_dispatch_edge(index, edge) || edge.to == to {
                        continue;
                    }
                    let impl_id = edge.to;
                    let impl_fid = files.def_file[impl_id];
                    let impl_is_test = index.definitions[impl_id].test
                        || files.files[impl_fid].is_test
                        || is_review_test_file(files.files[impl_fid].path);
                    all_src_scratch.push(impl_id);
                    if impl_fid != target_fid && !impl_is_test {
                        let aid = file_area_id[impl_fid];
                        if all_file_stamp[impl_fid] != stamp {
                            all_file_stamp[impl_fid] = stamp;
                            all_f_cnt += 1;
                        }
                        if all_area_stamp[aid] != stamp {
                            all_area_stamp[aid] = stamp;
                            all_a_cnt += 1;
                        }
                    }
                }
            }

            let cert_deg = dedup_count(&mut cert_src_scratch);
            let all_deg = dedup_count(&mut all_src_scratch);
            in_deg[to] = cert_deg;
            caller_files[to] = cert_f_cnt;
            caller_areas[to] = cert_a_cnt;
            possible_in_deg[to] = all_deg.saturating_sub(cert_deg);
            possible_caller_files[to] = all_f_cnt.saturating_sub(cert_f_cnt);
            possible_caller_areas[to] = all_a_cnt.saturating_sub(cert_a_cnt);
        }

        // Rank non-test production symbols by certain-link hub score so noisy
        // inferred name matches (`path`, `code`, `success`) never inflate hubs.
        let mut prod_scores: Vec<(usize, usize, usize, usize)> = (0..n)
            .filter(|&id| {
                central(&index.definitions[id]) && !files.files[files.def_file[id]].is_support
            })
            .map(|id| (caller_areas[id], caller_files[id], in_deg[id], id))
            .collect();
        let top_cutoff = (prod_scores.len() / 10).max(3);
        let prod_key = |&(areas, f_cnt, deg, id): &(usize, usize, usize, usize)| {
            (Reverse(areas), Reverse(f_cnt), Reverse(deg), id)
        };
        if prod_scores.len() > top_cutoff {
            prod_scores.select_nth_unstable_by_key(top_cutoff, prod_key);
        }
        let mut is_top = vec![false; n];
        for &(areas, f_cnt, deg, id) in prod_scores.iter().take(top_cutoff) {
            if deg >= 3 && (f_cnt >= 2 || areas >= 2) {
                is_top[id] = true;
            }
        }

        let mut is_hub = vec![false; n];
        for id in 0..n {
            let def = &index.definitions[id];
            if !central(def) || files.files[files.def_file[id]].is_support {
                continue;
            }
            is_hub[id] =
                caller_areas[id] >= 2 || (caller_files[id] >= 3 && in_deg[id] >= 4) || is_top[id];
        }

        let (community_of, community_count) = lpa_communities(index, &files, 24);

        Self {
            files,
            file_area_id,
            in_deg,
            caller_files,
            caller_areas,
            possible_in_deg,
            possible_caller_files,
            possible_caller_areas,
            is_hub,
            community_of,
            community_count,
        }
    }

    /// Returns `(is_bridge, cross_language, description)` for a non-test symbol.
    /// Uses certain links plus structural cross-boundary HTTP/SQL links,
    /// ignoring noisy inferred name-match calls/references.
    fn bridge_info(&self, index: &Index, id: usize) -> (bool, bool, Option<String>) {
        let def = &index.definitions[id];
        if !central(def) {
            return (false, false, None);
        }
        let self_fid = self.files.def_file[id];
        let self_meta = &self.files.files[self_fid];
        let self_lang = self_meta.indexed_lang.or(self_meta.lang).unwrap_or("text");
        let self_area = self.file_area_id[self_fid];
        let self_comm = self.community_of[id];

        let mut other_langs = BTreeSet::<&'static str>::new();
        let mut has_route_bridge = false;
        let mut in_comms = BTreeSet::<usize>::new();
        let mut out_comms = BTreeSet::<usize>::new();
        let mut in_areas = BTreeSet::<usize>::new();
        let mut out_areas = BTreeSet::<usize>::new();

        let mut inspect = |other: usize, incoming: bool, edge_kind: Kind| {
            if other == id {
                return;
            }
            let other_def = &index.definitions[other];
            let data_file_bridge = edge_kind == Kind::Data && other_def.kind == "file";
            if !central(other_def) && !data_file_bridge {
                return;
            }
            let other_fid = self.files.def_file[other];
            let other_meta = &self.files.files[other_fid];
            let other_lang = other_meta
                .indexed_lang
                .or(other_meta.lang)
                .unwrap_or("text");
            if other_lang != self_lang {
                other_langs.insert(other_lang);
            }
            if data_file_bridge {
                return;
            }
            if edge_kind == Kind::Route {
                has_route_bridge = true;
            }
            if let (Some(c1), Some(c2)) = (self_comm, self.community_of[other])
                && c1 != c2
            {
                if incoming {
                    in_comms.insert(c2);
                } else {
                    out_comms.insert(c2);
                }
            }
            let other_area = self.file_area_id[other_fid];
            if other_area != self_area {
                if incoming {
                    in_areas.insert(other_area);
                } else {
                    out_areas.insert(other_area);
                }
            }
        };

        let self_is_idl = is_idl_file(index, self_meta.path);
        let structural = |edge: &Edge, other: usize| {
            !edge.inferred
                || is_trait_dispatch_edge(index, edge)
                || matches!(edge.kind, Kind::Route | Kind::Data)
                || self_is_idl
                    != is_idl_file(index, self.files.files[self.files.def_file[other]].path)
        };
        let mut file_data_langs = Vec::<&'static str>::new();
        for edge in index.incoming(id) {
            if let Some(from) = edge.from {
                if structural(edge, from) {
                    inspect(from, true, edge.kind);
                }
            } else if edge.kind == Kind::Data {
                let other_fid = self.files.id_of(&edge.location.file);
                let other_meta = &self.files.files[other_fid];
                let other_lang = other_meta
                    .indexed_lang
                    .or(other_meta.lang)
                    .unwrap_or("text");
                if other_lang != self_lang {
                    file_data_langs.push(other_lang);
                }
            }
        }
        for edge in index.outgoing(id) {
            if structural(edge, edge.to) {
                inspect(edge.to, false, edge.kind);
            }
        }
        other_langs.extend(file_data_langs);

        if !other_langs.is_empty() {
            let langs: Vec<&str> = other_langs.into_iter().collect();
            return (true, true, Some(format!("{self_lang}↔{}", langs.join("/"))));
        }
        if has_route_bridge {
            return (true, false, Some("HTTP".to_owned()));
        }
        let cross_comm = (!in_comms.is_empty() && !out_comms.is_empty()) || in_comms.len() >= 2;
        if cross_comm {
            let all_comms: BTreeSet<usize> = in_comms.union(&out_comms).copied().collect();
            let count = all_comms.len() + 1;
            return (true, false, Some(format!("{count} communities")));
        }
        let cross_area = self.community_count < 2 && !in_areas.is_empty() && !out_areas.is_empty();
        if cross_area {
            let all_areas: BTreeSet<usize> = in_areas.union(&out_areas).copied().collect();
            let count = all_areas.len() + 1;
            return (true, false, Some(format!("{count} areas")));
        }
        (false, false, None)
    }
}

// ---------------------------------------------------------------------------
// Per-symbol test reachability & runner command synthesis

fn is_callable(def: &Definition) -> bool {
    matches!(def.kind.as_str(), "function" | "method")
}

fn is_entrypoint_main(def: &Definition) -> bool {
    is_callable(def) && matches!(name(def).rsplit("::").next(), Some("main" | "Main"))
}

/// Whether a changed symbol with zero reachable tests represents a genuine
/// unit-test coverage gap. Declarative IDL/OpenAPI/SQL schema files (`.proto`,
/// `.graphql`/`.gql`, `.prisma`, `.sql`, OpenAPI/Swagger specs) define API/data
/// contracts and DDL rather than host-language unit-tested functions, so they
/// never emit false coverage gaps while still surfacing any downstream tests
/// reached through callers.
fn is_coverage_gap_candidate(index: &Index, def: &Definition) -> bool {
    !def.test
        && !is_review_test_file(&def.location.file)
        && !is_schema_file(index, &def.location.file)
        && is_callable(def)
        && !is_entrypoint_main(def)
}

#[derive(Clone)]
struct TestFileHit {
    hops: usize,
    possible: bool,
    at: Location,
    note: Option<String>,
}

type TestHit = (usize, usize, bool);
type SymbolTests = (
    Vec<TestHit>,
    BTreeMap<String, TestFileHit>,
    BTreeSet<String>,
);

/// Returns `(test_hits, is_coverage_gap)` for changed symbol `id` using the
/// same reachability walk (`TEST_WALK` hops) and non-test callable filter as
/// `review`. A symbol covered by either a reaching test symbol or a reaching
/// test file is not a coverage gap.
pub(crate) fn changed_symbol_coverage(
    index: &Index,
    id: usize,
) -> (Vec<(usize, usize, bool)>, bool) {
    let (sym_tests, sym_files, _) = tests_for_symbol(index, id, TEST_WALK);
    let def = &index.definitions[id];
    let has_tests = !sym_tests.is_empty() || !sym_files.is_empty();
    let is_gap = !has_tests && is_coverage_gap_candidate(index, def);
    (sym_tests, is_gap)
}

/// Tests reaching one specific symbol `id`: returns
/// `(test_symbol_ids, test_file_hits, non_test_reached_files)`.
///
/// Always explores up to `TEST_WALK_NEAR` hops for full nearby test/file
/// coverage, then continues up to `walk_depth` (bounded by
/// [`TEST_WALK_MAX_VISITED`]) until at least one certain test or test file is
/// found so well-factored helpers several call layers below tests are not
/// falsely flagged as coverage gaps.
fn record_test(
    found: &mut BTreeMap<usize, (bool, usize)>,
    tid: usize,
    hops: usize,
    possible: bool,
) {
    let entry = found.entry(tid).or_insert((possible, hops));
    *entry = (*entry).min((possible, hops));
}

fn tests_for_symbol<'a>(index: &'a Index, id: usize, walk_depth: usize) -> SymbolTests {
    let definitions = &index.definitions;
    let mut found = BTreeMap::<usize, (bool, usize)>::new();

    if definitions[id].test {
        record_test(&mut found, id, 0, false);
    }
    for (tid, hops, inferred) in index.related_tests(id, 32) {
        record_test(&mut found, tid, hops, inferred);
    }
    // When `id` is a Rust `trait` or `Trait::method`, also fold tests reaching
    // its concrete `impl Trait for Type` methods via outgoing trait-dispatch edges.
    let trait_methods: Vec<usize> =
        if definitions[id].kind == "trait" && definitions[id].location.file.ends_with(".rs") {
            rust_trait_methods(index, id)
        } else if parent_rust_trait(index, id).is_some() {
            vec![id]
        } else {
            Vec::new()
        };
    for &tm_id in &trait_methods {
        if tm_id != id {
            for (tid, hops, inferred) in index.related_tests(tm_id, 32) {
                record_test(&mut found, tid, hops, inferred);
            }
        }
        for edge in index.outgoing(tm_id) {
            if !is_trait_dispatch_edge(index, edge) {
                continue;
            }
            let impl_id = edge.to;
            if definitions[impl_id].test {
                record_test(&mut found, impl_id, 1, true);
            }
            for (tid, hops, _) in index.related_tests(impl_id, 32) {
                record_test(&mut found, tid, hops + 1, true);
            }
        }
    }

    let mut file_hits = BTreeMap::<String, TestFileHit>::new();
    let mut reached_files = BTreeSet::<String>::new();
    if !definitions[id].test && !is_review_test_file(&definitions[id].location.file) {
        reached_files.insert(definitions[id].location.file.clone());
    }

    let near_depth = TEST_WALK_NEAR.min(walk_depth);
    let mut seen_symbols = HashSet::<usize>::with_capacity(32);
    let mut seen_scopes = HashSet::<&'a str>::new();
    let mut bridged_types = HashSet::<usize>::new();
    let mut data_orm_types = HashSet::<usize>::new();
    seen_symbols.insert(id);
    let mut frontier: Vec<(usize, bool, bool)> =
        vec![(id, false, parent_rust_trait(index, id).is_some())];
    for &tm_id in &trait_methods {
        if seen_symbols.insert(tm_id) {
            frontier.push((tm_id, false, true));
        }
    }
    let mut visited_symbols: Vec<usize> = vec![id];
    let mut links = HashMap::<Dependent<'a>, (&'a Edge, bool)>::new();
    let mut links_buf = Vec::<(Dependent<'a>, (&'a Edge, bool))>::new();
    let mut next = HashMap::<Dependent<'a>, (bool, &'a Edge)>::new();

    for hop in 1..=walk_depth {
        if hop > near_depth {
            let has_certain = found.values().any(|&(possible, _)| !possible)
                || file_hits.values().any(|hit| !hit.possible);
            if has_certain {
                break;
            }
        }
        if frontier.is_empty() {
            break;
        }
        next.clear();
        for &(curr, curr_possible, expand_trait_dispatch) in &frontier {
            let curr_file = &definitions[curr].location.file;
            links.clear();
            let mut consider = |key: Dependent<'a>, edge: &'a Edge, edge_possible: bool| {
                let already_seen = match key {
                    Dependent::Symbol(sym) => seen_symbols.contains(&sym),
                    Dependent::Scope(scope) => seen_scopes.contains(scope),
                };
                if already_seen {
                    return;
                }
                let link = links.entry(key).or_insert((edge, edge_possible));
                if (edge_possible, &edge.location) < (link.1, &link.0.location) {
                    *link = (edge, edge_possible);
                }
            };
            let curr_in_schema =
                index.is_schema_file(curr_file) && definitions[curr].kind != "file";
            for edge in index.incoming(curr) {
                let key = match edge.from {
                    Some(from) if from != curr => {
                        if curr_in_schema
                            && edge.kind == Kind::Data
                            && crate::index::is_type_like(&definitions[from].kind)
                        {
                            data_orm_types.insert(from);
                        }
                        Dependent::Symbol(from)
                    }
                    Some(_) => continue,
                    None if edge.location.file != *curr_file => {
                        Dependent::Scope(edge.location.file.as_str())
                    }
                    None => continue,
                };
                consider(key, edge, curr_possible || edge.inferred);
            }
            if data_orm_types.contains(&curr) {
                for member in index.owned_type_members(curr) {
                    let mdef = &definitions[member];
                    if mdef.test {
                        record_test(&mut found, member, hop, curr_possible);
                    }
                    for edge in index.incoming(member) {
                        let key = match edge.from {
                            Some(from) if from != curr && from != member => Dependent::Symbol(from),
                            Some(_) => continue,
                            None if edge.location.file != *curr_file
                                && edge.location.file != mdef.location.file =>
                            {
                                Dependent::Scope(edge.location.file.as_str())
                            }
                            None => continue,
                        };
                        consider(key, edge, curr_possible || edge.inferred);
                    }
                }
            }
            if expand_trait_dispatch {
                for edge in index.outgoing(curr) {
                    if is_trait_dispatch_edge(index, edge) {
                        consider(Dependent::Symbol(edge.to), edge, true);
                    }
                }
            }
            for edge in index.outgoing(curr) {
                if index.is_c_cpp_header_impl_edge(edge) {
                    consider(
                        Dependent::Symbol(edge.to),
                        edge,
                        curr_possible || edge.inferred,
                    );
                }
            }
            if let Some(target_type) = resolve_external_trait_impl_target(index, curr) {
                if curr != id {
                    let prefix_hops = hop.saturating_sub(1);
                    for (tid, rel_hops, _) in index.related_tests(curr, 32) {
                        record_test(&mut found, tid, prefix_hops + rel_hops, true);
                    }
                }
                if !seen_symbols.contains(&target_type) && bridged_types.insert(target_type) {
                    let target_file = &definitions[target_type].location.file;
                    for edge in index.incoming(target_type) {
                        let key = match edge.from {
                            Some(from) if from != target_type && from != curr => {
                                Dependent::Symbol(from)
                            }
                            Some(_) => continue,
                            None if edge.location.file != *target_file
                                && edge.location.file != *curr_file =>
                            {
                                Dependent::Scope(edge.location.file.as_str())
                            }
                            None => continue,
                        };
                        consider(key, edge, true);
                    }
                }
            }
            if links.is_empty() {
                continue;
            }
            links_buf.clear();
            links_buf.extend(links.drain());
            if links_buf.len() > TEST_WALK_FAN_OUT {
                links_buf.sort_unstable_by(|(ka, (ea, pa)), (kb, (eb, pb))| {
                    (*pa, &ea.location, *ka).cmp(&(*pb, &eb.location, *kb))
                });
                links_buf.truncate(TEST_WALK_FAN_OUT);
            }
            for &(key, (edge, possible)) in &links_buf {
                if next.get(&key).is_none_or(|&(prev_poss, prev_edge)| {
                    (possible, &edge.location) < (prev_poss, &prev_edge.location)
                }) {
                    next.insert(key, (possible, edge));
                }
            }
        }

        if next.is_empty() {
            break;
        }

        let mut level: Vec<(Dependent<'_>, bool, &Edge)> = next
            .drain()
            .map(|(dep, (possible, edge))| (dep, possible, edge))
            .collect();
        level.sort_unstable_by(|(da, pa, ea), (db, pb, eb)| {
            let loc_a = match *da {
                Dependent::Symbol(sym) => (false, &definitions[sym].location),
                Dependent::Scope(_) => (true, &ea.location),
            };
            let loc_b = match *db {
                Dependent::Symbol(sym) => (false, &definitions[sym].location),
                Dependent::Scope(_) => (true, &eb.location),
            };
            (*pa, loc_a, *da).cmp(&(*pb, loc_b, *db))
        });

        let seen_total = (seen_symbols.len() + seen_scopes.len()).saturating_sub(1);
        let room = TEST_WALK_MAX_VISITED.saturating_sub(seen_total);
        if room == 0 {
            break;
        }
        let capped = level.len() > room;
        if capped {
            level.truncate(room);
        }

        frontier.clear();
        for (dep, possible, edge) in level {
            match dep {
                Dependent::Symbol(tid) => {
                    seen_symbols.insert(tid);
                    visited_symbols.push(tid);
                    let file = &definitions[tid].location.file;
                    if definitions[tid].test {
                        record_test(&mut found, tid, hop, possible);
                    } else if is_review_test_file(file)
                        && (matches!(definitions[tid].kind.as_str(), "file" | "module")
                            || !index
                                .at(&Location {
                                    file: file.clone(),
                                    start: 1,
                                    end: usize::MAX,
                                })
                                .into_iter()
                                .any(|other| definitions[other].test))
                    {
                        file_hits
                            .entry(file.clone())
                            .or_insert_with(|| TestFileHit {
                                hops: hop,
                                possible,
                                at: edge.location.clone(),
                                note: None,
                            });
                        frontier.push((tid, possible, false));
                    } else {
                        if !is_review_test_file(file) {
                            reached_files.insert(file.clone());
                        }
                        frontier.push((tid, possible, false));
                    }
                }
                Dependent::Scope(file) => {
                    seen_scopes.insert(file);
                    if is_review_test_file(file) {
                        file_hits
                            .entry(file.to_owned())
                            .or_insert_with(|| TestFileHit {
                                hops: hop,
                                possible,
                                at: edge.location.clone(),
                                note: None,
                            });
                    } else {
                        reached_files.insert(file.to_owned());
                    }
                }
            }
        }

        if capped {
            break;
        }
    }

    if definitions[id].location.file.ends_with(".rb") {
        for (tid, hops, inferred) in rspec_subject_tests(index, &visited_symbols) {
            record_test(&mut found, tid, hops, inferred);
        }
    }

    let list: Vec<(usize, usize, bool)> = found
        .into_iter()
        .map(|(tid, (possible, hops))| (tid, hops, possible))
        .collect();
    (list, file_hits, reached_files)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Runner {
    Cargo,
    Nextest,
    Pytest,
    Js,
    Dart,
    Rspec,
    Go,
    Dotnet,
    Maven,
    Gradle,
    Phpunit,
    Mix,
    Swift,
    Fallback,
}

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

fn local_wrapper(workspace: &Workspace, root: &str, name: &str) -> Option<String> {
    let rel = join_rel(root, name);
    let metadata = fs::metadata(workspace.root.join(&rel)).ok()?;
    (metadata.is_file() && is_executable(&metadata)).then(|| {
        if root.is_empty() {
            format!("./{name}")
        } else {
            quote(&rel)
        }
    })
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    true
}

fn cargo_cmd(
    workspace: &Workspace,
    index: &Index,
    ws_info: &mut CargoWorkspaceInfo,
    def: &Definition,
) -> Option<(Runner, String, String, bool)> {
    let cmd = cargo_test_cmd(workspace, index, ws_info, def)?;
    let runner = if cmd.nextest {
        Runner::Nextest
    } else {
        Runner::Cargo
    };
    Some((runner, cmd.prefix, cmd.filter, cmd.exact_safe))
}

fn pytest_cmd(def: &Definition) -> Option<String> {
    let file = Path::new(&def.location.file);
    if file.extension()? != "py" {
        return None;
    }
    let stem = file.file_stem()?.to_str()?;
    if !(stem.starts_with("test_") || stem.ends_with("_test")) {
        return None;
    }
    let parts: Vec<&str> = name(def).split("::").collect();
    let collected = match parts.as_slice() {
        [_] => true,
        [class, _] => class.starts_with("Test"),
        _ => false,
    };
    collected.then(|| quote(&def.qualified))
}

fn pytest_file_cmd(file: &str) -> Option<String> {
    let path = Path::new(file);
    if path.extension()? != "py" {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    (stem.starts_with("test_") || stem.ends_with("_test")).then(|| quote(file))
}

fn go_package_prefix(index: &Index, file: &str) -> Option<String> {
    if !file.ends_with("_test.go") {
        return None;
    }
    let mod_dir = Path::new(file)
        .ancestors()
        .skip(1)
        .filter_map(Path::to_str)
        .find(|dir| index.files.contains_key(&join_rel(dir, "go.mod")))?;
    let rel_file = strip_root(mod_dir, file)?;
    let package = match Path::new(rel_file).parent().and_then(Path::to_str) {
        Some("") | None => ".".to_owned(),
        Some(dir) => format!("./{dir}"),
    };
    if mod_dir.is_empty() {
        Some(format!("go test {}", quote(&package)))
    } else {
        Some(format!("go test -C {} {}", quote(mod_dir), quote(&package)))
    }
}

fn go_cmd(index: &Index, def: &Definition) -> Option<(String, String)> {
    let file = &def.location.file;
    let test = name(def);
    if test.contains("::") || !test.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let prefix = go_package_prefix(index, file)?;
    Some((prefix, test.to_owned()))
}

fn js_cmd(workspace: &Workspace, index: &Index, file: &str) -> Option<(String, String)> {
    if !is_js_file(file) || !is_any_test_file(file) {
        return None;
    }
    let path = Path::new(file);
    for directory in path.ancestors().skip(1) {
        let dir = directory.to_str()?;
        let has = |name: &str| index.files.contains_key(&join_rel(dir, name));
        let configured = |prefix: &str| {
            index
                .files
                .keys()
                .any(|other| file_dir(other) == dir && file_name(other).starts_with(prefix))
        };
        let pkg_rel = join_rel(dir, "package.json");
        if index.files.contains_key(&pkg_rel)
            && let Ok(text) =
                justless_core::text::read_regular_to_string(&workspace.root.join(&pkg_rel))
            && let Ok(pkg) = serde_json::from_str::<Value>(&text)
        {
            let listed = |tool: &str| {
                ["dependencies", "devDependencies"]
                    .iter()
                    .any(|key| pkg[key].get(tool).is_some())
            };
            let jest = listed("jest") || pkg.get("jest").is_some() || configured("jest.config.");
            let vitest = listed("vitest") || configured("vitest.config.");
            let playwright = listed("@playwright/test") || configured("playwright.config.");
            let script = pkg["scripts"]["test"].as_str().unwrap_or_default();
            let prefix = match (jest, vitest) {
                (true, true) => return None,
                (false, true) => "npx vitest run",
                (true, false) => "npx jest",
                (false, false) => {
                    if script.starts_with("bun test") {
                        "bun test"
                    } else if script.starts_with("node ") && script.contains("--test") {
                        "node --test"
                    } else if script.starts_with("playwright test") || playwright {
                        "npx playwright test"
                    } else if script.starts_with("deno test") {
                        "deno test"
                    } else if has("bunfig.toml")
                        || ((has("bun.lock") || has("bun.lockb"))
                            && (listed("@types/bun") || listed("bun-types")))
                    {
                        "bun test"
                    } else if has("deno.json") || has("deno.jsonc") {
                        "deno test"
                    } else {
                        return None;
                    }
                }
            };
            return Some((prefix.to_owned(), quote(file)));
        }
        if has("bunfig.toml") {
            return Some(("bun test".to_owned(), quote(file)));
        }
        if has("deno.json") || has("deno.jsonc") {
            return Some(("deno test".to_owned(), quote(file)));
        }
        if configured("playwright.config.") {
            return Some(("npx playwright test".to_owned(), quote(file)));
        }
    }
    if let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(file))
        && (text.contains("'node:test'") || text.contains("\"node:test\""))
    {
        return Some(("node --test".to_owned(), quote(file)));
    }
    None
}

fn dart_cmd(workspace: &Workspace, index: &Index, file: &str) -> Option<(String, String)> {
    if !is_dart_test_path(file) {
        return None;
    }
    for directory in Path::new(file).ancestors().skip(1) {
        let pubspec = join_rel(directory.to_str()?, "pubspec.yaml");
        if index.files.contains_key(&pubspec) {
            let prefix = if is_flutter_pubspec(workspace, &pubspec) {
                "flutter test"
            } else {
                "dart test"
            };
            return Some((prefix.to_owned(), quote(file)));
        }
    }
    None
}

fn rspec_cmd(index: &Index, file: &str) -> Option<(String, String)> {
    if !file.ends_with("_spec.rb") {
        return None;
    }
    let path = Path::new(file);
    for directory in path.ancestors().skip(1) {
        let dir = directory.to_str()?;
        if index.files.contains_key(&join_rel(dir, "Gemfile")) {
            return Some(("bundle exec rspec".to_owned(), quote(file)));
        }
        if index.files.contains_key(&join_rel(dir, ".rspec")) {
            return Some(("rspec".to_owned(), quote(file)));
        }
    }
    Some(("rspec".to_owned(), quote(file)))
}

fn is_valid_dotted_path(path: &str) -> bool {
    !path.is_empty() && path.split('.').all(is_valid_ident)
}

fn surefire_class(name: &str) -> bool {
    name.starts_with("Test")
        || name.ends_with("Test")
        || name.ends_with("Tests")
        || name.ends_with("TestCase")
}

fn abstract_types(text: &str) -> HashSet<String> {
    let mut names = HashSet::new();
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
                names.insert(name);
            }
        }
    }
    names
}

/// Outermost types in `file` (below namespaces the index records) mapped to
/// whether they hold an indexed test, plus the first indexed test outside any type.
fn polyglot_file_types(index: &Index, file: &str) -> (BTreeMap<String, bool>, Option<String>) {
    let definitions = &index.definitions;
    let mut ids = index.at(&Location {
        file: file.to_owned(),
        start: 0,
        end: usize::MAX,
    });
    ids.sort_by_key(|&id| definitions[id].location.start);
    let namespaces: Vec<&str> = ids
        .iter()
        .map(|&id| &definitions[id])
        .filter(|def| def.kind == "module")
        .map(name)
        .collect();
    let local = |qualified: &str| -> String {
        namespaces
            .iter()
            .filter_map(|ns| {
                qualified
                    .strip_prefix(*ns)
                    .and_then(|rest| rest.strip_prefix("::"))
            })
            .min_by_key(|rest| rest.len())
            .unwrap_or(qualified)
            .to_owned()
    };
    let mut types = BTreeMap::<String, bool>::new();
    let mut loose = None;
    for &id in &ids {
        let def = &definitions[id];
        if matches!(def.kind.as_str(), "module" | "file" | "import" | "imports") {
            continue;
        }
        let local_name = local(name(def));
        let depth = local_name.matches("::").count();
        let outer = local_name.split("::").next().unwrap_or_default().to_owned();
        if depth == 0
            && matches!(
                def.kind.as_str(),
                "class" | "struct" | "enum" | "record" | "object" | "actor" | "interface"
            )
        {
            types.entry(outer.clone()).or_insert(false);
        }
        if def.test {
            if depth > 0 {
                types.insert(outer, true);
            } else if loose.is_none() {
                loose = Some(local_name);
            }
        }
    }
    (types, loose)
}

fn affected_fallback(workspace: &Workspace, runner_cmd: &str) -> (Runner, String, String) {
    (
        Runner::Fallback,
        format!(
            "{} test --affected -- {runner_cmd}",
            workspace.invocation().files
        ),
        String::new(),
    )
}

fn dotnet_cmds(workspace: &Workspace, index: &Index, file: &str) -> Vec<(Runner, String, String)> {
    if !file.ends_with(".cs") || !is_polyglot_test_file(file) {
        return Vec::new();
    }
    let is_solution = |name: &str| name.ends_with(".sln") || name.ends_with(".slnx");
    let ancestors: Vec<&str> = Path::new(file)
        .ancestors()
        .skip(1)
        .filter_map(Path::to_str)
        .collect();
    let mut prefix: Option<String> = None;
    for &dir in &ancestors {
        let slns: Vec<&String> = index
            .files
            .keys()
            .filter(|other| file_dir(other) == dir && is_solution(file_name(other)))
            .collect();
        if let [sln] = slns.as_slice() {
            let has_proj_here = index.files.keys().any(|other| {
                file_dir(other) == dir
                    && matches!(
                        Path::new(other).extension().and_then(|e| e.to_str()),
                        Some("csproj" | "fsproj" | "vbproj")
                    )
            });
            prefix = Some(if dir.is_empty() && !has_proj_here {
                "dotnet test".to_owned()
            } else {
                format!("dotnet test {}", quote(sln))
            });
            break;
        }
    }
    if prefix.is_none() {
        for &dir in &ancestors {
            let projs: Vec<&String> = index
                .files
                .keys()
                .filter(|other| file_dir(other) == dir && other.ends_with(".csproj"))
                .collect();
            if let [proj] = projs.as_slice() {
                prefix = Some(if dir.is_empty() {
                    "dotnet test".to_owned()
                } else {
                    format!("dotnet test {}", quote(proj))
                });
                break;
            }
        }
    }
    let Some(prefix) = prefix else {
        return Vec::new();
    };
    let text =
        justless_core::text::read_regular_to_string(&workspace.root.join(file)).unwrap_or_default();
    let namespaces: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("namespace ")?;
            let ns = rest
                .split(|c: char| c == ';' || c == '{' || c.is_whitespace())
                .next()
                .unwrap_or("");
            (!ns.is_empty()).then(|| ns.to_owned())
        })
        .collect();
    let ns_prefix = match namespaces.as_slice() {
        [] => Some(None),
        [one] if is_valid_dotted_path(one) => Some(Some(one.as_str())),
        _ => None,
    };
    let Some(ns_prefix) = ns_prefix else {
        return vec![affected_fallback(workspace, &prefix)];
    };
    let (types, _) = polyglot_file_types(index, file);
    let bases = abstract_types(&text);
    let mut classes: Vec<String> = types
        .into_iter()
        .filter(|(class, tested)| {
            !bases.contains(class)
                && (*tested || class.ends_with("Test") || class.ends_with("Tests"))
                && is_valid_ident(class)
        })
        .map(|(class, _)| match ns_prefix {
            Some(ns) => format!("FullyQualifiedName~{ns}.{class}"),
            None => format!("FullyQualifiedName~{class}"),
        })
        .collect();
    if classes.is_empty()
        && let Some(stem) = Path::new(file).file_stem().and_then(|s| s.to_str())
        && (stem.ends_with("Test") || stem.ends_with("Tests"))
        && is_valid_ident(stem)
    {
        classes.push(match ns_prefix {
            Some(ns) => format!("FullyQualifiedName~{ns}.{stem}"),
            None => format!("FullyQualifiedName~{stem}"),
        });
    }
    if classes.is_empty() {
        return vec![affected_fallback(workspace, &prefix)];
    }
    classes
        .into_iter()
        .map(|filter| (Runner::Dotnet, prefix.clone(), filter))
        .collect()
}

fn jvm_cmds(workspace: &Workspace, index: &Index, file: &str) -> Vec<(Runner, String, String)> {
    if !(file.ends_with(".java") || file.ends_with(".kt")) || !is_polyglot_test_file(file) {
        return Vec::new();
    }
    let mut kind_and_dir = None;
    for directory in Path::new(file).ancestors().skip(1) {
        let Some(dir) = directory.to_str() else {
            continue;
        };
        let has = |name: &str| index.files.contains_key(&join_rel(dir, name));
        let maven = has("pom.xml");
        let gradle = has("build.gradle")
            || has("build.gradle.kts")
            || has("settings.gradle")
            || has("settings.gradle.kts");
        match (maven, gradle) {
            (true, true) => return Vec::new(),
            (true, false) => {
                kind_and_dir = Some((Runner::Maven, dir.to_owned()));
                break;
            }
            (false, true) => {
                kind_and_dir = Some((Runner::Gradle, dir.to_owned()));
                break;
            }
            (false, false) => {}
        }
    }
    let Some((runner, dir)) = kind_and_dir else {
        return Vec::new();
    };
    let prefix = match runner {
        Runner::Maven => {
            let pom = join_rel(&dir, "pom.xml");
            let reactor = justless_core::text::read_regular_to_string(&workspace.root.join(&pom))
                .is_ok_and(|text| text.contains("<modules>"));
            let mut cmd = if dir.is_empty() {
                let wrapper = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };
                let bin = local_wrapper(workspace, &dir, wrapper).unwrap_or_else(|| "mvn".into());
                format!("{bin} test")
            } else {
                format!("mvn -f {} test", quote(&pom))
            };
            if reactor {
                cmd.push_str(" -DfailIfNoTests=false");
            }
            cmd
        }
        Runner::Gradle => {
            if dir.is_empty() {
                let wrapper = if cfg!(windows) {
                    "gradlew.bat"
                } else {
                    "gradlew"
                };
                let bin =
                    local_wrapper(workspace, &dir, wrapper).unwrap_or_else(|| "gradle".into());
                format!("{bin} test")
            } else {
                format!("gradle -p {} test", quote(&dir))
            }
        }
        _ => return Vec::new(),
    };
    let text =
        justless_core::text::read_regular_to_string(&workspace.root.join(file)).unwrap_or_default();
    let package = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("package ")?;
        let pkg = rest.trim().trim_end_matches(';').trim();
        (!pkg.is_empty()).then(|| pkg.to_owned())
    });
    if let Some(ref pkg) = package
        && !is_valid_dotted_path(pkg)
    {
        return vec![affected_fallback(workspace, &prefix)];
    }
    let (types, _) = polyglot_file_types(index, file);
    let bases = abstract_types(&text);
    let qualifies = |class: &str, tested: bool| match runner {
        Runner::Maven => surefire_class(class) || tested,
        Runner::Gradle => {
            tested || surefire_class(class) || class.ends_with("Spec") || class.ends_with("IT")
        }
        _ => false,
    };
    let qualify = |class: &str| match &package {
        Some(pkg) => format!("{pkg}.{class}"),
        None => class.to_owned(),
    };
    let mut classes: Vec<String> = types
        .into_iter()
        .filter(|(class, tested)| {
            !bases.contains(class) && qualifies(class, *tested) && is_valid_ident(class)
        })
        .map(|(class, _)| qualify(&class))
        .collect();
    if classes.is_empty()
        && let Some(stem) = Path::new(file).file_stem().and_then(|s| s.to_str())
        && qualifies(stem, false)
        && is_valid_ident(stem)
    {
        classes.push(qualify(stem));
    }
    if classes.is_empty() {
        return vec![affected_fallback(workspace, &prefix)];
    }
    classes
        .into_iter()
        .map(|fqn| (runner, prefix.clone(), fqn))
        .collect()
}

fn phpunit_cmd(workspace: &Workspace, index: &Index, file: &str) -> Option<(String, String)> {
    if !file.ends_with(".php") || !(is_polyglot_test_file(file) || file.ends_with("Test.php")) {
        return None;
    }
    const CONFIGS: &[&str] = &["phpunit.xml", "phpunit.xml.dist", "phpunit.dist.xml"];
    for directory in Path::new(file).ancestors().skip(1) {
        let dir = directory.to_str()?;
        let config = CONFIGS
            .iter()
            .map(|name| join_rel(dir, name))
            .find(|rel| index.files.contains_key(rel));
        if config.is_none() && !index.files.contains_key(&join_rel(dir, "composer.json")) {
            continue;
        }
        let local_name = if cfg!(windows) {
            "vendor/bin/phpunit.bat"
        } else {
            "vendor/bin/phpunit"
        };
        let bin = local_wrapper(workspace, dir, local_name)
            .or_else(|| {
                let rel = join_rel(dir, local_name);
                index.files.contains_key(&rel).then(|| {
                    if dir.is_empty() {
                        format!("./{local_name}")
                    } else {
                        quote(&rel)
                    }
                })
            })
            .unwrap_or_else(|| "phpunit".to_owned());
        let prefix = match config {
            Some(cfg) if !dir.is_empty() => format!("{bin} -c {}", quote(&cfg)),
            _ => bin,
        };
        let arg = if file.starts_with('-') {
            format!("./{file}")
        } else {
            file.to_owned()
        };
        return Some((prefix, quote(&arg)));
    }
    None
}

fn mix_cmd(workspace: &Workspace, index: &Index, file: &str) -> Option<(Runner, String, String)> {
    if !file.ends_with("_test.exs") {
        return None;
    }
    for directory in Path::new(file).ancestors().skip(1) {
        let dir = directory.to_str()?;
        if index.files.contains_key(&join_rel(dir, "mix.exs")) {
            if dir.is_empty() {
                let arg = if file.starts_with('-') {
                    format!("./{file}")
                } else {
                    file.to_owned()
                };
                return Some((Runner::Mix, "mix test".to_owned(), quote(&arg)));
            }
            return Some(affected_fallback(workspace, "mix test"));
        }
    }
    None
}

fn swift_cmds(workspace: &Workspace, index: &Index, file: &str) -> Vec<(Runner, String, String)> {
    if !file.ends_with(".swift") || !is_polyglot_test_file(file) {
        return Vec::new();
    }
    let Some(dir) = Path::new(file)
        .ancestors()
        .skip(1)
        .filter_map(Path::to_str)
        .find(|dir| index.files.contains_key(&join_rel(dir, "Package.swift")))
    else {
        return Vec::new();
    };
    let prefix = if dir.is_empty() {
        "swift test".to_owned()
    } else {
        format!("swift test --package-path {}", quote(dir))
    };
    let Some(relative) = strip_root(dir, file) else {
        return Vec::new();
    };
    let Some(target) = relative
        .strip_prefix("Tests/")
        .and_then(|r| r.split('/').next())
    else {
        return Vec::new();
    };
    if relative.matches('/').count() < 2 || !is_valid_ident(target) {
        return vec![affected_fallback(workspace, &prefix)];
    }
    let (types, loose) = polyglot_file_types(index, file);
    if loose.is_some() {
        return vec![affected_fallback(workspace, &prefix)];
    }
    let mut classes: Vec<String> = types
        .into_iter()
        .filter(|(class, tested)| {
            (*tested || class.ends_with("Test") || class.ends_with("Tests"))
                && is_valid_ident(class)
        })
        .map(|(class, _)| format!("{target}.{class}"))
        .collect();
    if classes.is_empty()
        && let Some(stem) = Path::new(file).file_stem().and_then(|s| s.to_str())
        && (stem.ends_with("Test") || stem.ends_with("Tests"))
        && is_valid_ident(stem)
    {
        classes.push(format!("{target}.{stem}"));
    }
    if classes.is_empty() {
        return vec![affected_fallback(workspace, &prefix)];
    }
    classes
        .into_iter()
        .map(|filter| (Runner::Swift, prefix.clone(), filter))
        .collect()
}

fn file_runner_cmds(
    workspace: &Workspace,
    index: &Index,
    file: &str,
) -> Vec<(Runner, String, String)> {
    if let Some((p, f)) = js_cmd(workspace, index, file) {
        return vec![(Runner::Js, p, f)];
    }
    if let Some((p, f)) = dart_cmd(workspace, index, file) {
        return vec![(Runner::Dart, p, f)];
    }
    if let Some((p, f)) = rspec_cmd(index, file) {
        return vec![(Runner::Rspec, p, f)];
    }
    if let Some(f) = pytest_file_cmd(file) {
        return vec![(Runner::Pytest, "pytest".to_owned(), f)];
    }
    if let Some(p) = go_package_prefix(index, file) {
        return vec![(Runner::Go, p, String::new())];
    }
    let dotnet = dotnet_cmds(workspace, index, file);
    if !dotnet.is_empty() {
        return dotnet;
    }
    let jvm = jvm_cmds(workspace, index, file);
    if !jvm.is_empty() {
        return jvm;
    }
    if let Some((p, f)) = phpunit_cmd(workspace, index, file) {
        return vec![(Runner::Phpunit, p, f)];
    }
    if let Some(item) = mix_cmd(workspace, index, file) {
        return vec![item];
    }
    swift_cmds(workspace, index, file)
}

fn synthesize_commands(
    workspace: &Workspace,
    index: &Index,
    tests: &[(usize, usize, bool)],
    files: &BTreeMap<String, TestFileHit>,
) -> (Vec<String>, usize) {
    let mut ws_info = CargoWorkspaceInfo::load(workspace, index);
    let mut groups = BTreeMap::<(Runner, String), Vec<String>>::new();
    let mut cargo_exact = HashMap::<String, bool>::new();
    let mut push = |runner: Runner, prefix: String, filter: String| {
        let list = groups.entry((runner, prefix)).or_default();
        if !list.contains(&filter) {
            list.push(filter);
        }
    };
    for &(id, _, _) in tests {
        let def = &index.definitions[id];
        if let Some((runner, p, f, exact_safe)) = cargo_cmd(workspace, index, &mut ws_info, def) {
            if runner == Runner::Cargo {
                cargo_exact
                    .entry(p.clone())
                    .and_modify(|safe| *safe &= exact_safe)
                    .or_insert(exact_safe);
            }
            push(runner, p, f);
        } else if let Some(f) = pytest_cmd(def) {
            push(Runner::Pytest, "pytest".into(), f);
        } else if let Some((p, f)) = go_cmd(index, def) {
            push(Runner::Go, p, f);
        } else {
            for (runner, p, f) in file_runner_cmds(workspace, index, &def.location.file) {
                push(runner, p, f);
            }
        }
    }
    for file in files.keys() {
        for (runner, p, f) in file_runner_cmds(workspace, index, file) {
            push(runner, p, f);
        }
    }
    let mut left = 0usize;
    let mut commands = Vec::new();
    for ((runner, prefix), mut filters) in groups {
        if runner == Runner::Go && filters.iter().any(|f| !f.is_empty()) {
            filters.retain(|f| !f.is_empty());
        }
        left += filters.len().saturating_sub(FILTERS);
        filters.truncate(FILTERS);
        match runner {
            Runner::Cargo => {
                let exact = cargo_exact.get(&prefix).copied().unwrap_or(false);
                commands.push(format_cargo_command(false, &prefix, &filters, exact));
            }
            Runner::Nextest => {
                commands.push(format_cargo_command(true, &prefix, &filters, false));
            }
            Runner::Pytest | Runner::Js | Runner::Dart | Runner::Rspec | Runner::Mix => {
                commands.push(format!("{prefix} {}", filters.join(" ")));
            }
            Runner::Go if filters.is_empty() || (filters.len() == 1 && filters[0].is_empty()) => {
                commands.push(prefix);
            }
            Runner::Go if filters.len() == 1 => {
                commands.push(format!("{prefix} -run '^{}$'", filters[0]));
            }
            Runner::Go => {
                commands.push(format!("{prefix} -run '^({})$'", filters.join("|")));
            }
            Runner::Dotnet => {
                commands.push(format!("{prefix} --filter {}", quote(&filters.join("|"))));
            }
            Runner::Maven => {
                commands.push(format!("{prefix} -Dtest={}", quote(&filters.join(","))));
            }
            Runner::Gradle => {
                let flags: Vec<String> = filters
                    .iter()
                    .map(|f| format!("--tests {}", quote(f)))
                    .collect();
                commands.push(format!("{prefix} {}", flags.join(" ")));
            }
            Runner::Phpunit => {
                for f in filters {
                    commands.push(format!("{prefix} {f}"));
                }
            }
            Runner::Swift => {
                let expr = filters
                    .iter()
                    .map(|f| format!("{}/", regex_escaped(f)))
                    .collect::<Vec<_>>()
                    .join("|");
                commands.push(format!("{prefix} --filter {}", quote(&expr)));
            }
            Runner::Fallback => {
                commands.push(prefix);
            }
        }
    }
    (commands, left)
}

// ---------------------------------------------------------------------------
// Core review computation & rendering

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RiskTier {
    Low,
    Medium,
    High,
}

impl RiskTier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

struct ChangedSymbolInfo {
    id: usize,
    added: usize,
    deleted: usize,
    is_new: bool,
    is_hub: bool,
    is_bridge: bool,
    cross_lang: bool,
    bridge_desc: Option<String>,
    reachable_tests: usize,
}

struct DeletedSymbolInfo {
    name: String,
    kind: String,
    file: String,
    old: (usize, usize),
    removed_lines: usize,
    external_callers: usize,
    certain_external_callers: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum OwnedDependent {
    Symbol(usize),
    Scope(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum BlastVia {
    Symbol(usize),
    Deleted(usize),
}

struct BlastItem {
    hop: usize,
    dependent: OwnedDependent,
    location: Location,
    relationship: &'static str,
    via_name: String,
    via_key: BlastVia,
    possible: bool,
    via_hub: bool,
    via_bridge: bool,
    via_deleted: bool,
}

pub fn scope_label(since: &Since) -> String {
    match since {
        Since::Head => "HEAD".to_owned(),
        Since::Staged => "staged".to_owned(),
        Since::Base { name, short, .. } => format!("base {name} @ {short}"),
    }
}

fn scope_json(since: &Since) -> (String, Option<Value>) {
    match since {
        Since::Head => ("HEAD".to_owned(), None),
        Since::Staged => ("staged".to_owned(), None),
        Since::Base {
            name,
            commit,
            short,
        } => (
            format!("base:{name}"),
            Some(json!({"ref": name, "merge_base": commit, "short": short})),
        ),
    }
}

fn format_delta(added: usize, deleted: usize) -> String {
    format!("+{added} -{deleted}")
}

fn format_line_ranges(ranges: &[(usize, usize)]) -> String {
    let shown: Vec<String> = ranges
        .iter()
        .take(4)
        .map(|&(start, end)| {
            if start == end {
                format!("L{start}")
            } else {
                format!("L{start}-{end}")
            }
        })
        .collect();
    if ranges.len() > 4 {
        format!("{}, +{} more", shown.join(", "), ranges.len() - 4)
    } else {
        shown.join(", ")
    }
}

/// Attribute per-symbol `(+added, -deleted)` counts from non-whitespace hunks
/// of `diff` against the symbols in `index`.
fn symbol_churn(index: &Index, diff: &FileDiff) -> BTreeMap<usize, (usize, usize)> {
    let mut counts = BTreeMap::<usize, (usize, usize)>::new();
    let pick_innermost = |line: usize| -> Option<usize> {
        let overlapping = index.at(&Location {
            file: diff.path.clone(),
            start: line,
            end: line,
        });
        overlapping
            .iter()
            .copied()
            .find(|&id| !matches!(index.definitions[id].kind.as_str(), "file" | "module"))
            .or_else(|| overlapping.first().copied())
    };
    for hunk in diff.hunks.iter().filter(|h| !h.whitespace_only) {
        for &line in &hunk.added_lines {
            if let Some(id) = pick_innermost(line) {
                counts.entry(id).or_default().0 += 1;
            }
        }
        if hunk.deleted > 0 {
            let probe = hunk.deleted_after.max(1);
            if let Some(id) = pick_innermost(probe).or_else(|| pick_innermost(probe + 1)) {
                counts.entry(id).or_default().1 += hunk.deleted;
            }
        }
    }
    counts
}

/// Extract the exact touched definitions in `file` for semantic line ranges
/// (same innermost + declaration rule as `impact::seeded`, letting concrete
/// symbols win ties against `"file"`/`"module"` wrappers).
fn touched_symbols_in_ranges(index: &Index, file: &str, ranges: &[(usize, usize)]) -> Vec<usize> {
    let definitions = &index.definitions;
    let mut ids = BTreeSet::new();
    for &(start, end) in ranges {
        let overlapping = index.at(&Location {
            file: file.to_owned(),
            start,
            end,
        });
        let has_concrete = overlapping
            .iter()
            .any(|&id| !matches!(definitions[id].kind.as_str(), "file" | "module"));
        for &id in &overlapping {
            if has_concrete && matches!(definitions[id].kind.as_str(), "file" | "module") {
                continue;
            }
            let span = &definitions[id].location;
            let declared = (start..=end).contains(&definitions[id].declaration);
            let innermost = !overlapping.iter().any(|&other| {
                if has_concrete && matches!(definitions[other].kind.as_str(), "file" | "module") {
                    return false;
                }
                let inner = &definitions[other].location;
                inner != span && span.start <= inner.start && inner.end <= span.end
            });
            if declared || innermost {
                ids.insert(id);
            }
        }
    }
    ids.into_iter().collect()
}

struct DetectedDeletion {
    file: String,
    name: String,
    kind: String,
    old: (usize, usize),
    removed: Vec<Removed>,
}

struct DeletedCallers {
    deleted_symbols: Vec<DeletedSymbolInfo>,
    blast_items: Vec<BlastItem>,
    transitive_seeds: Vec<(usize, bool)>,
    direct_tests: Vec<(usize, bool)>,
    direct_test_files: BTreeMap<String, TestFileHit>,
}

fn map_rebuilt_def(index: &Index, rebuilt_def: &Definition) -> Option<usize> {
    let candidates = index.at(&rebuilt_def.location);
    candidates
        .iter()
        .copied()
        .find(|&id| {
            let d = &index.definitions[id];
            d.qualified == rebuilt_def.qualified
                && d.location == rebuilt_def.location
                && d.kind == rebuilt_def.kind
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|&id| index.definitions[id].qualified == rebuilt_def.qualified)
        })
}

fn innermost_concrete_at(index: &Index, file: &str, line: usize) -> Option<usize> {
    defs_at_line(index, file, line)
        .into_iter()
        .filter(|&id| !matches!(index.definitions[id].kind.as_str(), "file" | "module"))
        .min_by_key(|&id| {
            let span = &index.definitions[id].location;
            span.end.saturating_sub(span.start)
        })
}

/// Resolves per-deleted-symbol callers from a single `Index::with_removed`
/// rebuild so every deleted symbol gets its own exact `external_callers` count
/// and every direct external caller gets its real reference location and target
/// symbol name (never fabricating self-dependencies or unrelated edges).
fn resolve_deleted_symbols(
    workspace: &Workspace,
    index: &Index,
    detected: &[DetectedDeletion],
    modified_files: &BTreeSet<String>,
) -> DeletedCallers {
    let mut result = DeletedCallers {
        deleted_symbols: Vec::with_capacity(detected.len()),
        blast_items: Vec::new(),
        transitive_seeds: Vec::new(),
        direct_tests: Vec::new(),
        direct_test_files: BTreeMap::new(),
    };
    if detected.is_empty() {
        return result;
    }

    let mut removed = Vec::<(&str, &Removed)>::new();
    let mut entry_to_del = Vec::<usize>::new();
    let mut short_fps = Vec::<Fingerprint>::new();
    let mut seen_shorts = HashSet::<&str>::new();
    for (del_idx, del) in detected.iter().enumerate() {
        let short_name = del.name.rsplit("::").next().unwrap_or(del.name.as_str());
        if seen_shorts.insert(short_name) {
            short_fps.push(Fingerprint::new(short_name));
        }
        for item in &del.removed {
            removed.push((del.file.as_str(), item));
            entry_to_del.push(del_idx);
        }
    }

    let rust_texts: Vec<(&str, String)> = index
        .fingerprints
        .iter()
        .filter(|(file, fp)| {
            file.ends_with(".rs") && short_fps.iter().any(|needle| fp.includes(*needle))
        })
        .filter_map(|(file, _)| {
            let text =
                justless_core::text::read_regular_to_string(&workspace.source_path(file).ok()?)
                    .ok()?;
            Some((file.as_str(), text))
        })
        .collect();
    let wider: Vec<(&str, &str)> = rust_texts
        .iter()
        .map(|(file, text)| (*file, text.as_str()))
        .collect();

    let rebuilt = if removed.is_empty() && wider.is_empty() {
        None
    } else {
        index.with_removed(&removed, &wider)
    };

    let Some((rebuilt_index, restored_entries)) = rebuilt else {
        for del in detected {
            result.deleted_symbols.push(DeletedSymbolInfo {
                name: del.name.clone(),
                kind: del.kind.clone(),
                file: del.file.clone(),
                old: del.old,
                removed_lines: del.old.1.saturating_sub(del.old.0) + 1,
                external_callers: 0,
                certain_external_callers: 0,
            });
        }
        return result;
    };

    let mut restored_by_del = vec![Vec::<usize>::new(); detected.len()];
    let mut all_restored = HashSet::<usize>::new();
    for (entry_idx, ids) in restored_entries.into_iter().enumerate() {
        let del_idx = entry_to_del[entry_idx];
        for id in ids {
            all_restored.insert(id);
            restored_by_del[del_idx].push(id);
        }
    }

    let mut transitive_map = BTreeMap::<usize, bool>::new();
    let mut direct_test_map = BTreeMap::<usize, bool>::new();

    type DeletedRef = (bool, Location, &'static str, String);
    for (del_idx, del) in detected.iter().enumerate() {
        // Best edge per external dependent for this specific deleted symbol.
        let mut ext_refs = BTreeMap::<OwnedDependent, DeletedRef>::new();
        for &restored_id in &restored_by_del[del_idx] {
            let via_name = name(&rebuilt_index.definitions[restored_id]).to_owned();
            let mut dep_edges: Vec<(Option<usize>, &Edge)> = rebuilt_index
                .incoming(restored_id)
                .map(|edge| (edge.from, edge))
                .collect();
            if parent_rust_trait(&rebuilt_index, restored_id).is_some() {
                dep_edges.extend(
                    rebuilt_index
                        .outgoing(restored_id)
                        .filter(|edge| is_trait_dispatch_edge(&rebuilt_index, edge))
                        .map(|edge| (Some(edge.to), edge)),
                );
            }
            dep_edges.extend(
                rebuilt_index
                    .outgoing(restored_id)
                    .filter(|edge| rebuilt_index.is_c_cpp_header_impl_edge(edge))
                    .map(|edge| (Some(edge.to), edge)),
            );
            for (rebuilt_dep, edge) in dep_edges {
                if rebuilt_dep.is_some_and(|from| all_restored.contains(&from)) {
                    continue;
                }
                let dep = match rebuilt_dep {
                    Some(rebuilt_from) => {
                        let rdef = &rebuilt_index.definitions[rebuilt_from];
                        if rdef.kind == "file" {
                            if edge.location.file == del.file {
                                continue;
                            }
                            OwnedDependent::Scope(edge.location.file.clone())
                        } else if let Some(caller_id) = map_rebuilt_def(index, rdef) {
                            OwnedDependent::Symbol(caller_id)
                        } else if let Some(caller_id) =
                            innermost_concrete_at(index, &edge.location.file, edge.location.start)
                        {
                            OwnedDependent::Symbol(caller_id)
                        } else {
                            if edge.location.file == del.file {
                                continue;
                            }
                            OwnedDependent::Scope(edge.location.file.clone())
                        }
                    }
                    None => {
                        if edge.location.file == del.file {
                            continue;
                        }
                        OwnedDependent::Scope(edge.location.file.clone())
                    }
                };
                match dep {
                    OwnedDependent::Symbol(caller_id) => {
                        let def = &index.definitions[caller_id];
                        let is_test = def.test || is_review_test_file(&def.location.file);
                        if def.test {
                            direct_test_map
                                .entry(caller_id)
                                .and_modify(|p| *p &= edge.inferred)
                                .or_insert(edge.inferred);
                        } else if is_test {
                            result
                                .direct_test_files
                                .entry(def.location.file.clone())
                                .and_modify(|existing| {
                                    if (edge.inferred, &edge.location)
                                        < (existing.possible, &existing.at)
                                    {
                                        existing.possible = edge.inferred;
                                        existing.at = edge.location.clone();
                                    }
                                })
                                .or_insert_with(|| TestFileHit {
                                    hops: 1,
                                    possible: edge.inferred,
                                    at: edge.location.clone(),
                                    note: Some(format!("references deleted {}", del.name)),
                                });
                        } else {
                            transitive_map
                                .entry(caller_id)
                                .and_modify(|p| *p &= edge.inferred)
                                .or_insert(edge.inferred);
                            if !modified_files.contains(&def.location.file) {
                                let candidate = (
                                    edge.inferred,
                                    edge.location.clone(),
                                    edge_relationship(&rebuilt_index, edge),
                                    via_name.clone(),
                                );
                                ext_refs
                                    .entry(OwnedDependent::Symbol(caller_id))
                                    .and_modify(|existing| {
                                        if (candidate.0, &candidate.1) < (existing.0, &existing.1) {
                                            *existing = candidate.clone();
                                        }
                                    })
                                    .or_insert(candidate);
                            }
                        }
                    }
                    OwnedDependent::Scope(file) => {
                        if is_review_test_file(&file) {
                            result
                                .direct_test_files
                                .entry(file)
                                .and_modify(|existing| {
                                    if (edge.inferred, &edge.location)
                                        < (existing.possible, &existing.at)
                                    {
                                        existing.possible = edge.inferred;
                                        existing.at = edge.location.clone();
                                    }
                                })
                                .or_insert_with(|| TestFileHit {
                                    hops: 1,
                                    possible: edge.inferred,
                                    at: edge.location.clone(),
                                    note: Some(format!("references deleted {}", del.name)),
                                });
                        } else if !modified_files.contains(&file) {
                            let candidate = (
                                edge.inferred,
                                edge.location.clone(),
                                edge_relationship(&rebuilt_index, edge),
                                via_name.clone(),
                            );
                            ext_refs
                                .entry(OwnedDependent::Scope(file))
                                .and_modify(|existing| {
                                    if (candidate.0, &candidate.1) < (existing.0, &existing.1) {
                                        *existing = candidate.clone();
                                    }
                                })
                                .or_insert(candidate);
                        }
                    }
                }
            }
        }

        // Suppress file-scope imports in files that already have a concrete symbol caller
        // for this deleted symbol so callers are neither duplicated nor double-counted.
        let concrete_files: HashSet<&str> = ext_refs
            .keys()
            .filter_map(|dep| match dep {
                OwnedDependent::Symbol(id) => Some(index.definitions[*id].location.file.as_str()),
                OwnedDependent::Scope(_) => None,
            })
            .collect();
        let filtered: Vec<(OwnedDependent, DeletedRef)> = ext_refs
            .into_iter()
            .filter(|(dep, _)| match dep {
                OwnedDependent::Scope(file) => !concrete_files.contains(file.as_str()),
                OwnedDependent::Symbol(_) => true,
            })
            .collect();

        let external_callers = filtered.len();
        let certain_external_callers = filtered
            .iter()
            .filter(|(_, (possible, ..))| !*possible)
            .count();

        result.deleted_symbols.push(DeletedSymbolInfo {
            name: del.name.clone(),
            kind: del.kind.clone(),
            file: del.file.clone(),
            old: del.old,
            removed_lines: del.old.1.saturating_sub(del.old.0) + 1,
            external_callers,
            certain_external_callers,
        });

        for (dependent, (possible, location, rel, via_name)) in filtered {
            result.blast_items.push(BlastItem {
                hop: 1,
                dependent,
                location,
                relationship: rel,
                via_name,
                via_key: BlastVia::Deleted(del_idx),
                possible,
                via_hub: false,
                via_bridge: false,
                via_deleted: true,
            });
        }
    }

    result.transitive_seeds = transitive_map.into_iter().collect();
    result.direct_tests = direct_test_map.into_iter().collect();
    result
}

/// Conservative check for whether a single removed Rust line could have deleted
/// an indexed symbol (or a symbol missing from `current_names` for mixed hunks).
/// Returning `true` triggers exact `git show` + `rust_syntax::parse` verification.
fn rust_line_may_delete_symbol(
    line: &str,
    pure_deletion: bool,
    current_names: &HashSet<&str>,
) -> bool {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let is_ident_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    let is_ident_cont = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    let mut i = 0usize;
    let mut prev_non_ws = 0u8;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            prev_non_ws = b'"';
            continue;
        }
        if b == b'!' {
            // Custom item macro `foo! bar { ... }` has whitespace + ident after `!`.
            let mut j = i + 1;
            let had_ws = j < len && bytes[j].is_ascii_whitespace();
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if had_ws && j < len && is_ident_start(bytes[j]) {
                return true;
            }
            prev_non_ws = b;
            i += 1;
            continue;
        }
        if !is_ident_start(b) {
            prev_non_ws = b;
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < len && is_ident_cont(bytes[i]) {
            i += 1;
        }
        let tok = &line[start..i];
        let after_ptr = prev_non_ws == b'*';
        let after_quote = prev_non_ws == b'\'';
        let after_raw = prev_non_ws == b'#';
        prev_non_ws = bytes[i - 1];

        if after_raw {
            continue;
        }
        match tok {
            "mod" | "macro_rules" => return true,
            "fn" | "struct" | "enum" | "union" | "trait" | "type" | "const" | "static" => {
                if (tok == "const" && after_ptr) || (tok == "static" && after_quote) {
                    continue;
                }
                // `fn(T) -> U` function-pointer type (immediately followed by `(`).
                if tok == "fn" && i < len && bytes[i] == b'(' {
                    continue;
                }
                if pure_deletion {
                    return true;
                }
                // Skip whitespace to peek the next token after the keyword.
                let mut j = i;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= len {
                    // Multiline declaration (`pub fn\n  name()`): verify via parse.
                    return true;
                }
                // Handle `const fn` / `const unsafe fn` / `const extern ... fn`.
                if tok == "const" && is_ident_start(bytes[j]) {
                    let mut k = j + 1;
                    while k < len && is_ident_cont(bytes[k]) {
                        k += 1;
                    }
                    if matches!(&line[j..k], "fn" | "unsafe" | "extern") {
                        continue;
                    }
                }
                // Handle `static mut NAME`.
                if tok == "static" && line[j..].starts_with("mut") {
                    let after_mut = j + 3;
                    if after_mut < len && bytes[after_mut].is_ascii_whitespace() {
                        j = after_mut;
                        while j < len && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                    }
                }
                // Handle raw identifiers `r#ident`.
                if line[j..].starts_with("r#") {
                    j += 2;
                }
                if j >= len || !is_ident_start(bytes[j]) {
                    return true;
                }
                let ident_start = j;
                j += 1;
                while j < len && is_ident_cont(bytes[j]) {
                    j += 1;
                }
                let ident = &line[ident_start..j];
                if !current_names.contains(ident) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `line` opens a `/*` block comment outside `//` line comments and
/// double-quoted string literals (so glob patterns like `/*.md` in doc comments
/// or strings do not falsely trigger old-file parsing).
fn has_unquoted_block_comment_open(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'/' {
            if bytes[i + 1] == b'/' {
                return false;
            }
            if bytes[i + 1] == b'*' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Whether `ident` appears as a whole ASCII identifier anywhere in `lines`.
fn contains_ident(lines: &[String], ident: &str) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    lines.iter().any(|line| {
        let bytes = line.as_bytes();
        line.match_indices(ident).any(|(at, _)| {
            let left_ok = at == 0 || !is_ident(bytes[at - 1]);
            let end = at + ident.len();
            let right_ok = end == bytes.len() || !is_ident(bytes[end]);
            left_ok && right_ok
        })
    })
}

/// Conservative pre-check for Rust files: returns `false` only when no hunk in
/// `diff` could have deleted or renamed an indexed symbol.
fn rust_diff_may_delete_symbol(
    index: &Index,
    diff: &FileDiff,
    file_defs: &[usize],
    current_names: &HashSet<&str>,
) -> bool {
    if index.errors.contains_key(&diff.path) {
        return true;
    }
    for hunk in diff.hunks.iter().filter(|h| !h.whitespace_only) {
        if hunk.has_block_comment_open {
            return true;
        }
        if hunk.deleted == 0 {
            continue;
        }
        let pure_deletion = hunk.new_count == 0;
        if hunk
            .rem_lines
            .iter()
            .any(|line| rust_line_may_delete_symbol(line, pure_deletion, current_names))
        {
            return true;
        }
        // Catch multiline declaration renames (`pub fn\n old_name()` -> `pub fn\n new_name()`)
        // whose keyword sat before the hunk while the identifier line inside the hunk changed.
        if !pure_deletion {
            let hunk_end = hunk.new_start + hunk.new_count.saturating_sub(1);
            let split_header_rename = file_defs.iter().any(|&id| {
                let def = &index.definitions[id];
                if !(def.location.start < hunk.new_start
                    && hunk.new_start <= def.declaration
                    && def.declaration <= hunk_end)
                {
                    return false;
                }
                let n = name(def);
                let tail = n.rsplit("::").next().unwrap_or(n);
                !contains_ident(&hunk.rem_lines, tail)
            });
            if split_header_rename {
                return true;
            }
        }
    }
    false
}

/// Unified single-parse detection of deleted symbols across both pure-deletion
/// hunks (`new_count == 0`) and mixed `(-D +A)` hunks, skipping `git show` +
/// parsing on Rust files whose removed lines cannot possibly delete a symbol.
fn detect_deleted_symbols(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    file_diffs: &[FileDiff],
    staged_differs: &HashSet<String>,
) -> Vec<DetectedDeletion> {
    let rev = since.rev();
    let mut detected = Vec::<DetectedDeletion>::new();
    let mut existing_deleted = HashSet::<(String, String)>::new();
    let mut parsers: Option<Parsers> = None;

    for diff in file_diffs {
        if diff.semantic_deleted == 0
            || diff.new_file
            || diff.deleted_file
            || diff.binary
            || diff.is_pure_rename()
            || diff.is_whitespace_only()
            || !index.files.contains_key(&diff.path)
            || staged_differs.contains(&diff.path)
            || classify_file(index, &diff.path, diff.added + diff.deleted)
                == FileCategory::Generated
        {
            continue;
        }
        let is_rust = diff.path.ends_with(".rs");
        let idl_lang = index.idl_language(&diff.path);
        if !is_rust
            && idl_lang.is_none()
            && index.grammar(&diff.path).is_none()
            && Grammar::for_file(&diff.path).is_none()
        {
            continue;
        }

        let file_defs = index.at(&Location {
            file: diff.path.clone(),
            start: 0,
            end: usize::MAX,
        });
        let current_names: HashSet<&str> = file_defs
            .iter()
            .flat_map(|&id| {
                let n = name(&index.definitions[id]);
                let tail = n.rsplit("::").next().unwrap_or(n);
                [n, tail]
            })
            .collect();

        if is_rust && !rust_diff_may_delete_symbol(index, diff, &file_defs, &current_names) {
            continue;
        }

        let show_path = diff.old_path.as_deref().unwrap_or(&diff.path);
        let Ok(out) = workspace.git(&["show", &format!("{rev}:./{show_path}")]) else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(text) = String::from_utf8(out.stdout) else {
            continue;
        };

        // Parse the old file ONCE, extracting both display symbols and `Removed` items.
        let mut old_syms = Vec::<(String, String, usize, usize)>::new();
        let mut parsed_removed = Vec::<(usize, usize, Removed)>::new();
        if is_rust {
            let Ok(syntax) = justless_syntax::rust_syntax::parse(&text) else {
                continue;
            };
            for sym in syntax.symbols {
                old_syms.push((sym.path.join("::"), sym.kind.clone(), sym.start, sym.end));
                parsed_removed.push((sym.start, sym.end, Removed::Rust(sym)));
            }
        } else if let Some(idl_lang) = IdlLanguage::detect(&diff.path, &text).or(idl_lang) {
            let facts = idl_graph::parse(idl_lang, &text);
            for def in facts.definitions {
                old_syms.push((def.path.clone(), def.kind.clone(), def.start, def.end));
                parsed_removed.push((def.start, def.end, Removed::Foreign(def)));
            }
        } else if let Some(grammar) = Grammar::detect(&diff.path, &text) {
            let p = parsers.get_or_insert_with(Parsers::default);
            let Ok(facts) = p.parse(grammar, &text) else {
                continue;
            };
            for def in facts.definitions {
                old_syms.push((def.path.clone(), def.kind.clone(), def.start, def.end));
                parsed_removed.push((def.start, def.end, Removed::Foreign(def)));
            }
        }
        if old_syms.is_empty() {
            continue;
        }

        let file_start = detected.len();

        // 1. Pure-deletion hunks (`new_count == 0`): symbols fully inside `old` range.
        for hunk in diff
            .hunks
            .iter()
            .filter(|h| !h.whitespace_only && h.new_count == 0 && h.old_count > 0)
        {
            let first = hunk.old_start;
            let last = hunk.old_start + hunk.old_count.saturating_sub(1);
            let inside = |s: usize, e: usize| first <= s && e <= last;
            for (sym_name, sym_kind, start, end) in &old_syms {
                let nested = old_syms.iter().any(|(_, _, s, e)| {
                    (s, e) != (start, end) && inside(*s, *e) && s <= start && end <= e
                });
                if inside(*start, *end)
                    && !nested
                    && existing_deleted.insert((diff.path.clone(), sym_name.clone()))
                {
                    detected.push(DetectedDeletion {
                        file: diff.path.clone(),
                        name: sym_name.clone(),
                        kind: sym_kind.clone(),
                        old: (*start, *end),
                        removed: Vec::new(),
                    });
                }
            }
        }

        // 2. Mixed-hunk deletions: outermost symbols missing from `current_names`.
        for (sym_name, sym_kind, start, end) in &old_syms {
            if matches!(sym_kind.as_str(), "file" | "module" | "imports") {
                continue;
            }
            let tail = sym_name.rsplit("::").next().unwrap_or(sym_name.as_str());
            if current_names.contains(sym_name.as_str()) || current_names.contains(tail) {
                continue;
            }
            let nested_in_removed = old_syms.iter().any(|(on, _, os, oe)| {
                (*os, *oe) != (*start, *end)
                    && *os <= *start
                    && *end <= *oe
                    && !current_names.contains(on.as_str())
                    && !current_names.contains(on.rsplit("::").next().unwrap_or(on.as_str()))
            });
            if nested_in_removed {
                continue;
            }
            if existing_deleted.insert((diff.path.clone(), sym_name.clone())) {
                detected.push(DetectedDeletion {
                    file: diff.path.clone(),
                    name: sym_name.clone(),
                    kind: sym_kind.clone(),
                    old: (*start, *end),
                    removed: Vec::new(),
                });
            }
        }

        if detected.len() > file_start {
            for (start, end, definition) in parsed_removed {
                if let Some(holder) = detected[file_start..]
                    .iter_mut()
                    .find(|del| del.old.0 <= start && end <= del.old.1)
                {
                    holder.removed.push(definition);
                }
            }
        }
    }

    detected
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn render_review(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    depth: usize,
    budget: usize,
    as_json: bool,
) -> Result<String> {
    render_review_with_files(workspace, index, since, depth, budget, as_json).map(|(out, _)| out)
}

fn collect_value_files(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(file)) = map.get("file") {
                out.insert(file.clone());
            }
            for child in map.values() {
                collect_value_files(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_value_files(item, out);
            }
        }
        _ => {}
    }
}

fn collect_section_files(sections: &[Section], shown: &[usize]) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    for (section, &count) in sections.iter().zip(shown) {
        for value in &section.values[..count] {
            collect_value_files(value, &mut files);
        }
    }
    files
}

fn render_review_with_files(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    depth: usize,
    budget: usize,
    as_json: bool,
) -> Result<(String, BTreeSet<String>)> {
    let file_diffs = collect_diff(workspace, since)?;

    if file_diffs.is_empty() {
        let msg = since.nothing_changed(workspace);
        if as_json {
            let (scope, base) = scope_json(since);
            let mut obj = Map::new();
            obj.insert("scope".into(), json!(scope));
            if let Some(base) = base {
                obj.insert("base".into(), base);
            }
            obj.insert("depth".into(), json!(depth));
            obj.insert("risk".into(), json!("low"));
            obj.insert("risk_reasons".into(), json!([]));
            obj.insert(
                "files".into(),
                json!({"total": 0, "source": 0, "test": 0, "generated": 0, "other": 0}),
            );
            obj.insert(
                "lines".into(),
                json!({"added": 0, "deleted": 0, "semantic_added": 0, "semantic_deleted": 0}),
            );
            obj.insert(
                "blast_radius_summary".into(),
                json!({
                    "total": 0,
                    "certain": 0,
                    "possible": 0,
                    "by_hop": {},
                    "beyond_depth": 0,
                    "hubs_touched": 0,
                    "bridges_touched": 0,
                }),
            );
            for key in [
                "changed_symbols",
                "blast_radius",
                "untested_symbols",
                "tests",
                "commands",
                "diff_summary",
                "notes",
            ] {
                obj.insert(key.into(), json!([]));
            }
            obj.insert("message".into(), json!(msg));
            obj.insert("omitted".into(), json!({}));
            obj.insert("capped".into(), json!(false));
            return Ok((
                format!("{}\n", serde_json::to_string(&obj)?),
                BTreeSet::new(),
            ));
        }
        return Ok((format!("{msg}\n"), BTreeSet::new()));
    }

    let diffs_by_path: BTreeMap<&str, &FileDiff> =
        file_diffs.iter().map(|d| (d.path.as_str(), d)).collect();

    // For `--staged`, detect files where the working tree differs from the index
    // in one Git call so we never attribute working-tree symbols to staged diffs.
    let staged_differs: HashSet<String> = if matches!(since, Since::Staged) {
        workspace
            .git(&["diff", "--name-only", "-z", "--", "."])
            .ok()
            .filter(|out| out.status.success())
            .map(|out| nul_paths(&out.stdout).map(str::to_owned).collect())
            .unwrap_or_default()
    } else {
        HashSet::new()
    };

    // Count files by category & total lines.
    let mut source_files = 0usize;
    let mut test_files = 0usize;
    let mut generated_files = 0usize;
    let mut other_files = 0usize;
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;
    let mut semantic_added = 0usize;
    let mut semantic_deleted = 0usize;
    let mut prod_semantic_churn = 0usize;

    let mut modified_files = BTreeSet::<String>::new();
    let mut touched_ids = BTreeSet::<usize>::new();
    let mut per_symbol_churn = BTreeMap::<usize, (usize, usize)>::new();

    for diff in &file_diffs {
        let cat = classify_file(index, &diff.path, diff.added + diff.deleted);
        match cat {
            FileCategory::Source => source_files += 1,
            FileCategory::Test => test_files += 1,
            FileCategory::Generated => generated_files += 1,
            FileCategory::Other => other_files += 1,
        }
        total_added += diff.added;
        total_deleted += diff.deleted;
        if cat != FileCategory::Generated {
            semantic_added += diff.semantic_added;
            semantic_deleted += diff.semantic_deleted;
            if cat == FileCategory::Source {
                prod_semantic_churn += diff.semantic_added + diff.semantic_deleted;
            }
            if !diff.is_pure_rename() && !diff.is_whitespace_only() {
                modified_files.insert(diff.path.clone());
                if !diff.deleted_file
                    && !diff.binary
                    && index.files.contains_key(&diff.path)
                    && !staged_differs.contains(&diff.path)
                {
                    let ranges = diff.semantic_ranges();
                    if !ranges.is_empty() {
                        let ids = touched_symbols_in_ranges(index, &diff.path, &ranges);
                        touched_ids.extend(ids.iter().copied());
                        for (id, delta) in symbol_churn(index, diff) {
                            let entry = per_symbol_churn.entry(id).or_default();
                            entry.0 += delta.0;
                            entry.1 += delta.1;
                        }
                    }
                }
            }
        }
    }

    let detected_deletions =
        detect_deleted_symbols(workspace, index, since, &file_diffs, &staged_differs);
    let deleted_callers =
        resolve_deleted_symbols(workspace, index, &detected_deletions, &modified_files);
    let deleted_symbols = deleted_callers.deleted_symbols;

    // Build architectural graph only when at least one current symbol was touched.
    let graph = (!touched_ids.is_empty()).then(|| ReviewGraph::build(index));

    // Reverse walk for blast radius from touched symbols up to `depth`, plus a
    // separate `depth - 1` walk from callers of deleted symbols (hop >= 2).
    let touched_vec: Vec<usize> = touched_ids.iter().copied().collect();
    let blast_walk: Walk<'_> = walk_with_external_traits(index, &touched_vec, depth);
    let del_seed_ids: Vec<usize> = deleted_callers
        .transitive_seeds
        .iter()
        .map(|&(id, _)| id)
        .collect();
    let del_seed_possible: HashMap<usize, bool> =
        deleted_callers.transitive_seeds.iter().copied().collect();
    let del_walk: Option<Walk<'_>> = (!del_seed_ids.is_empty())
        .then(|| walk_with_external_traits(index, &del_seed_ids, depth.saturating_sub(1)));

    // Collect per-symbol test coverage & aggregate reachable tests.
    let mut aggregate_tests = BTreeMap::<usize, (bool, usize)>::new();
    let mut aggregate_test_files = BTreeMap::<String, TestFileHit>::new();
    let mut keep_test = |tid: usize, hops: usize, possible: bool| {
        let entry = aggregate_tests.entry(tid).or_insert((possible, hops));
        *entry = (*entry).min((possible, hops));
    };
    let merge_test_file =
        |map: &mut BTreeMap<String, TestFileHit>, file: String, hit: TestFileHit| {
            map.entry(file)
                .and_modify(|existing| {
                    if (hit.possible, hit.hops) < (existing.possible, existing.hops)
                        || (existing.note.is_none() && hit.note.is_some())
                    {
                        *existing = hit.clone();
                    }
                })
                .or_insert(hit);
        };

    for &(tid, possible) in &deleted_callers.direct_tests {
        keep_test(tid, 1, possible);
    }
    for (file, hit) in deleted_callers.direct_test_files {
        merge_test_file(&mut aggregate_test_files, file, hit);
    }
    for &(caller_id, caller_possible) in &deleted_callers.transitive_seeds {
        let (sym_tests, sym_files, _) = tests_for_symbol(index, caller_id, depth.max(TEST_WALK));
        for (tid, hops, possible) in sym_tests {
            keep_test(tid, hops + 1, possible || caller_possible);
        }
        for (file, mut hit) in sym_files {
            hit.hops += 1;
            hit.possible |= caller_possible;
            merge_test_file(&mut aggregate_test_files, file, hit);
        }
    }

    let mut changed_infos = Vec::<ChangedSymbolInfo>::new();
    let mut sym_coverage = Vec::<(BTreeSet<String>, HashSet<String>)>::new();
    let mut hub_ids = BTreeSet::<usize>::new();
    let mut bridge_ids = BTreeSet::<usize>::new();

    if let Some(ref graph) = graph {
        for &id in &touched_ids {
            let def = &index.definitions[id];
            let (mut added, deleted) = per_symbol_churn.get(&id).copied().unwrap_or((0, 0));
            let is_new = diffs_by_path
                .get(def.location.file.as_str())
                .is_some_and(|d| d.new_file);
            if added == 0 && deleted == 0 && is_new {
                added = def.location.end.saturating_sub(def.location.start) + 1;
            }
            let is_hub = graph.is_hub[id];
            let (is_bridge, cross_lang, bridge_desc) = graph.bridge_info(index, id);
            if is_hub {
                hub_ids.insert(id);
            }
            if is_bridge {
                bridge_ids.insert(id);
            }

            let (sym_tests, sym_files, sym_reached_files) =
                tests_for_symbol(index, id, depth.max(TEST_WALK));
            let mut covered_test_files = HashSet::<String>::new();
            for &(tid, _, _) in &sym_tests {
                covered_test_files.insert(index.definitions[tid].location.file.clone());
            }
            let extra_file_hits = sym_files
                .keys()
                .filter(|f| !covered_test_files.contains(f.as_str()))
                .count();
            for file in sym_files.keys() {
                covered_test_files.insert(file.clone());
            }
            let reachable_tests = sym_tests.len() + extra_file_hits;
            for (tid, hops, possible) in sym_tests {
                keep_test(tid, hops, possible);
            }
            for (file, hit) in sym_files {
                merge_test_file(&mut aggregate_test_files, file, hit);
            }

            changed_infos.push(ChangedSymbolInfo {
                id,
                added,
                deleted,
                is_new,
                is_hub,
                is_bridge,
                cross_lang,
                bridge_desc,
                reachable_tests,
            });
            sym_coverage.push((sym_reached_files, covered_test_files));
        }
    }

    // Augment test reachability with JS/TS (barrels, dynamic imports, Deno),
    // Ruby (require/require_relative), Dart/Flutter (import/export/part), and
    // TypeGraph (Java, Kotlin, C#, PHP, Elixir, Swift), evaluating per source
    // file so covered files never mask untested sibling files.
    let mut extra_notes = Vec::<String>::new();
    let mut all_reached_files: BTreeSet<String> = touched_vec
        .iter()
        .chain(&del_seed_ids)
        .map(|&id| index.definitions[id].location.file.clone())
        .chain(
            blast_walk
                .levels
                .iter()
                .chain(del_walk.iter().flat_map(|w| w.levels.iter()))
                .flat_map(|lvl| {
                    lvl.iter().map(|r| match r.dependent {
                        Dependent::Symbol(id) => index.definitions[id].location.file.clone(),
                        Dependent::Scope(file) => file.to_owned(),
                    })
                }),
        )
        .collect();
    for diff in &file_diffs {
        if !diff.deleted_file && modified_files.contains(&diff.path) {
            all_reached_files.insert(diff.path.clone());
        }
    }

    let js_files: Vec<String> = all_reached_files
        .iter()
        .filter(|f| is_js_file(f))
        .cloned()
        .collect();
    if !js_files.is_empty() {
        let js_graph = JsGraph::build(workspace, index);
        let deno_roots: Vec<String> = index
            .files
            .keys()
            .filter(|f| matches!(file_name(f), "deno.json" | "deno.jsonc"))
            .map(|f| file_dir(f).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut js_cache = HashMap::<String, BTreeMap<String, (usize, String)>>::new();
        let mut js_reach_for_file = |file: &str| -> BTreeMap<String, (usize, String)> {
            if let Some(cached) = js_cache.get(file) {
                return cached.clone();
            }
            let start = [file.to_owned()];
            let reach = js_graph.reach_from(index, &start);
            let mut hits = BTreeMap::<String, (usize, String)>::new();
            for (test_file, (line, why, _)) in reach.test_files {
                hits.entry(test_file).or_insert((line, why));
            }
            if let Some((barrel, importer, line, spec)) = reach.alias_barrels.first() {
                extra_notes.push(format!(
                    "Barrel re-export {barrel} is imported via path alias '{spec}' at {importer}:{line}; run full suite."
                ));
            }
            if let Some((barrel, line, spec)) = reach.unresolved_barrels.first() {
                extra_notes.push(format!(
                    "Barrel {barrel}:{line} has unresolved re-export '{spec}'; run full suite."
                ));
            }
            if let Some((importer, line, kind, target)) = reach.computed_hits.first() {
                extra_notes.push(format!(
                    "Computed {kind} at {importer}:{line} may load {target}; run full suite."
                ));
            }
            let deno_root = deno_roots
                .iter()
                .filter(|root| strip_root(root, file).is_some())
                .max_by_key(|root| root.len());
            if let Some(root) = deno_root {
                for (test_file, (line, why)) in js_graph.reach_deno_tests(index, &start) {
                    hits.entry(test_file).or_insert((line, why));
                }
                for cand in deno_convention_tests(index, root, file) {
                    hits.entry(cand).or_insert_with(|| {
                        (1, format!("matches changed {file} by Deno test convention"))
                    });
                }
            }
            js_cache.insert(file.to_owned(), hits.clone());
            hits
        };

        for (info, (reached_files, covered_test_files)) in
            changed_infos.iter_mut().zip(&mut sym_coverage)
        {
            for file in reached_files.iter().filter(|f| is_js_file(f)) {
                for (test_file, (line, why)) in js_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        test_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: test_file.clone(),
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                    if covered_test_files.insert(test_file) {
                        info.reachable_tests += 1;
                    }
                }
            }
        }
        for file in &js_files {
            if !is_any_test_file(file) {
                for (test_file, (line, why)) in js_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        test_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: test_file,
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                }
            }
        }
        for file in &js_files {
            if is_shared_js_config_or_setup(file) {
                extra_notes.push(format!(
                    "Shared JS/TS test config or setup {file} touched; run full suite."
                ));
            } else if let Some(cfg) = config_reference(workspace, index, "", file) {
                extra_notes.push(format!(
                    "{file} is referenced by runner config {cfg}; run full suite."
                ));
            }
        }
    }

    let ruby_files: Vec<String> = all_reached_files
        .iter()
        .filter(|f| f.ends_with(".rb") || is_shared_ruby_helper(f))
        .cloned()
        .collect();
    if !ruby_files.is_empty() {
        let ruby_graph = RubyGraph::build(workspace, index);
        let mut ruby_cache = HashMap::<String, BTreeMap<String, (usize, String)>>::new();
        let mut ruby_reach_for_file = |file: &str| -> BTreeMap<String, (usize, String)> {
            if let Some(cached) = ruby_cache.get(file) {
                return cached.clone();
            }
            let hits = ruby_graph.reach_from(&[file.to_owned()]).test_files;
            ruby_cache.insert(file.to_owned(), hits.clone());
            hits
        };
        for (info, (reached_files, covered_test_files)) in
            changed_infos.iter_mut().zip(&mut sym_coverage)
        {
            for file in reached_files.iter().filter(|f| f.ends_with(".rb")) {
                for (spec_file, (line, why)) in ruby_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        spec_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: spec_file.clone(),
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                    if covered_test_files.insert(spec_file) {
                        info.reachable_tests += 1;
                    }
                }
            }
        }
        for file in ruby_files.iter().filter(|f| f.ends_with(".rb")) {
            for (spec_file, (line, why)) in ruby_reach_for_file(file) {
                merge_test_file(
                    &mut aggregate_test_files,
                    spec_file.clone(),
                    TestFileHit {
                        hops: 1,
                        possible: false,
                        at: Location {
                            file: spec_file,
                            start: line,
                            end: line,
                        },
                        note: Some(why),
                    },
                );
            }
        }
        if ruby_files.iter().any(|f| is_shared_ruby_helper(f)) {
            extra_notes.push("Shared Ruby test helper touched; run full RSpec suite.".into());
        } else if let Some((loader_file, line, kind)) = ruby_graph.dynamic_loaders.first()
            && ruby_files
                .iter()
                .any(|f| f.ends_with(".rb") && !f.ends_with("_spec.rb"))
        {
            extra_notes.push(format!(
                "Dynamic Ruby loading ({kind} at {loader_file}:{line}); additional specs may be affected."
            ));
        }
    }

    let dart_files: Vec<String> = all_reached_files
        .iter()
        .filter(|f| f.ends_with(".dart") || is_shared_dart_helper(f))
        .cloned()
        .collect();
    if !dart_files.is_empty() {
        let dart_graph = DartGraph::build(workspace, index);
        let pubspec_roots: Vec<String> = index
            .files
            .keys()
            .filter(|f| file_name(f) == "pubspec.yaml")
            .map(|f| file_dir(f).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut dart_cache = HashMap::<String, BTreeMap<String, (usize, String)>>::new();
        let mut dart_reach_for_file = |file: &str| -> BTreeMap<String, (usize, String)> {
            if let Some(cached) = dart_cache.get(file) {
                return cached.clone();
            }
            let mut hits = dart_graph.reach_from(&[file.to_owned()]).test_files;
            let root = pubspec_roots
                .iter()
                .filter(|r| strip_root(r, file).is_some())
                .max_by_key(|r| r.len());
            if let Some(root) = root {
                for cand in dart_convention_tests(index, root, file) {
                    hits.entry(cand).or_insert_with(|| {
                        (1, format!("matches changed {file} by Dart test convention"))
                    });
                }
            }
            dart_cache.insert(file.to_owned(), hits.clone());
            hits
        };
        for (info, (reached_files, covered_test_files)) in
            changed_infos.iter_mut().zip(&mut sym_coverage)
        {
            for file in reached_files.iter().filter(|f| f.ends_with(".dart")) {
                for (test_file, (line, why)) in dart_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        test_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: test_file.clone(),
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                    if covered_test_files.insert(test_file) {
                        info.reachable_tests += 1;
                    }
                }
            }
        }
        for file in dart_files.iter().filter(|f| f.ends_with(".dart")) {
            if is_dart_test_path(file) && modified_files.contains(file) {
                merge_test_file(
                    &mut aggregate_test_files,
                    file.clone(),
                    TestFileHit {
                        hops: 0,
                        possible: false,
                        at: Location {
                            file: file.clone(),
                            start: 1,
                            end: 1,
                        },
                        note: None,
                    },
                );
            } else {
                for (test_file, (line, why)) in dart_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        test_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: test_file,
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                }
            }
        }
        if dart_files.iter().any(|f| is_shared_dart_helper(f)) {
            extra_notes.push(
                "Shared Dart/Flutter test helper or config touched; run full test suite.".into(),
            );
        } else if let Some((site, line)) = dart_graph.reflection_sites.first()
            && dart_files
                .iter()
                .any(|f| f.ends_with(".dart") && !is_dart_test_path(f))
        {
            extra_notes.push(format!(
                "Dynamic Dart reflection (dart:mirrors at {site}:{line}); additional tests may be affected."
            ));
        }
    }

    let type_files: Vec<String> = all_reached_files
        .iter()
        .filter(|f| Family::of(f).is_some())
        .cloned()
        .collect();
    if !type_files.is_empty() {
        let type_graph = TypeGraph::build(workspace, index);
        let mut type_reached_all = BTreeSet::<String>::new();
        let mut type_cache =
            HashMap::<String, (BTreeMap<String, (usize, String)>, BTreeSet<String>)>::new();
        let mut type_reach_for_file = |file: &str| -> BTreeMap<String, (usize, String)> {
            if let Some((hits, reached)) = type_cache.get(file) {
                type_reached_all.insert(file.to_owned());
                type_reached_all.extend(reached.iter().cloned());
                return hits.clone();
            }
            let reach = type_graph.reach_from(&[file.to_owned()]);
            type_reached_all.insert(file.to_owned());
            type_reached_all.extend(reach.reached_files.iter().cloned());
            type_cache.insert(
                file.to_owned(),
                (reach.test_files.clone(), reach.reached_files),
            );
            reach.test_files
        };
        for (info, (reached_files, covered_test_files)) in
            changed_infos.iter_mut().zip(&mut sym_coverage)
        {
            for file in reached_files.iter().filter(|f| Family::of(f).is_some()) {
                for (test_file, (line, why)) in type_reach_for_file(file) {
                    merge_test_file(
                        &mut aggregate_test_files,
                        test_file.clone(),
                        TestFileHit {
                            hops: 1,
                            possible: false,
                            at: Location {
                                file: test_file.clone(),
                                start: line,
                                end: line,
                            },
                            note: Some(why),
                        },
                    );
                    if covered_test_files.insert(test_file) {
                        info.reachable_tests += 1;
                    }
                }
            }
        }
        for file in &type_files {
            if is_polyglot_test_file(file) && modified_files.contains(file) {
                merge_test_file(
                    &mut aggregate_test_files,
                    file.clone(),
                    TestFileHit {
                        hops: 0,
                        possible: false,
                        at: Location {
                            file: file.clone(),
                            start: 1,
                            end: 1,
                        },
                        note: None,
                    },
                );
            }
            for (test_file, (line, why)) in type_reach_for_file(file) {
                merge_test_file(
                    &mut aggregate_test_files,
                    test_file.clone(),
                    TestFileHit {
                        hops: 1,
                        possible: false,
                        at: Location {
                            file: test_file,
                            start: line,
                            end: line,
                        },
                        note: Some(why),
                    },
                );
            }
        }
        if let Some((site, line, marker)) = type_graph
            .dynamic
            .iter()
            .find(|(site, _, _)| type_reached_all.contains(site))
        {
            extra_notes.push(format!(
                "{marker} at {site}:{line}: framework loads class dynamically; run full suite."
            ));
        }
    }

    // Sort changed symbols: production first, hubs/bridges first, higher churn first.
    changed_infos.sort_by_key(|info| {
        let def = &index.definitions[info.id];
        let is_test = def.test || is_review_test_file(&def.location.file);
        (
            is_test,
            !(info.is_hub || info.is_bridge),
            !info.is_hub,
            Reverse(info.added + info.deleted),
            &def.location,
            info.id,
        )
    });

    // Build external Blast Radius (strictly OUTSIDE modified files, non-test dependents).
    let mut blast_items = deleted_callers.blast_items;
    for (offset, level) in blast_walk.levels.iter().enumerate() {
        let hop = offset + 1;
        for reach in level {
            let (dep, dep_file, is_test_dep) = match reach.dependent {
                Dependent::Symbol(id) => {
                    let def = &index.definitions[id];
                    (
                        OwnedDependent::Symbol(id),
                        def.location.file.as_str(),
                        def.test || is_review_test_file(&def.location.file),
                    )
                }
                Dependent::Scope(file) => (
                    OwnedDependent::Scope(file.to_owned()),
                    file,
                    is_review_test_file(file),
                ),
            };
            if is_test_dep || modified_files.contains(dep_file) {
                continue;
            }
            blast_items.push(BlastItem {
                hop,
                dependent: dep,
                location: reach.edge.location.clone(),
                relationship: edge_relationship(index, reach.edge),
                via_name: name(&index.definitions[reach.via]).to_owned(),
                via_key: BlastVia::Symbol(reach.via),
                possible: reach.possible,
                via_hub: hub_ids.contains(&reach.via),
                via_bridge: bridge_ids.contains(&reach.via),
                via_deleted: false,
            });
        }
    }
    if let Some(ref dwalk) = del_walk {
        let mut seen_best = HashMap::<OwnedDependent, (usize, bool)>::new();
        for item in &blast_items {
            let entry = seen_best
                .entry(item.dependent.clone())
                .or_insert((item.hop, item.possible));
            *entry = (*entry).min((item.hop, item.possible));
        }
        let mut parent_possible = del_seed_possible;
        for (offset, level) in dwalk.levels.iter().enumerate() {
            let hop = offset + 2;
            let mut next_possible = HashMap::<usize, bool>::new();
            for reach in level {
                let via_possible = parent_possible.get(&reach.via).copied().unwrap_or(false);
                let possible = via_possible || reach.possible;
                if let Dependent::Symbol(id) = reach.dependent {
                    next_possible
                        .entry(id)
                        .and_modify(|p| *p &= possible)
                        .or_insert(possible);
                }
                let (dep, dep_file, is_test_dep) = match reach.dependent {
                    Dependent::Symbol(id) => {
                        let def = &index.definitions[id];
                        (
                            OwnedDependent::Symbol(id),
                            def.location.file.as_str(),
                            def.test || is_review_test_file(&def.location.file),
                        )
                    }
                    Dependent::Scope(file) => (
                        OwnedDependent::Scope(file.to_owned()),
                        file,
                        is_review_test_file(file),
                    ),
                };
                if is_test_dep || modified_files.contains(dep_file) {
                    continue;
                }
                if seen_best
                    .get(&dep)
                    .is_some_and(|&(prev_hop, prev_poss)| (prev_hop, prev_poss) <= (hop, possible))
                {
                    continue;
                }
                seen_best.insert(dep.clone(), (hop, possible));
                blast_items.push(BlastItem {
                    hop,
                    dependent: dep,
                    location: reach.edge.location.clone(),
                    relationship: edge_relationship(index, reach.edge),
                    via_name: name(&index.definitions[reach.via]).to_owned(),
                    via_key: BlastVia::Symbol(reach.via),
                    possible,
                    via_hub: hub_ids.contains(&reach.via),
                    via_bridge: bridge_ids.contains(&reach.via),
                    via_deleted: false,
                });
            }
            parent_possible = next_possible;
        }
    }
    // Suppress redundant `file scope` import lines when a concrete symbol in the
    // same file already appears as a dependent of the same `via` symbol.
    let concrete_file_via: BTreeSet<(&str, BlastVia)> = blast_items
        .iter()
        .filter_map(|b| match b.dependent {
            OwnedDependent::Symbol(id) => {
                Some((index.definitions[id].location.file.as_str(), b.via_key))
            }
            OwnedDependent::Scope(_) => None,
        })
        .collect();
    blast_items.retain(|b| match &b.dependent {
        OwnedDependent::Scope(file) => !concrete_file_via.contains(&(file.as_str(), b.via_key)),
        OwnedDependent::Symbol(_) => true,
    });
    let mut by_hop_counts = BTreeMap::<usize, usize>::new();
    for item in &blast_items {
        *by_hop_counts.entry(item.hop).or_default() += 1;
    }
    blast_items.sort_by(|a, b| {
        (
            a.hop,
            a.possible,
            !a.via_deleted,
            !(a.via_hub || a.via_bridge),
            &a.location,
            &a.via_name,
            &a.dependent,
            a.relationship,
        )
            .cmp(&(
                b.hop,
                b.possible,
                !b.via_deleted,
                !(b.via_hub || b.via_bridge),
                &b.location,
                &b.via_name,
                &b.dependent,
                b.relationship,
            ))
    });

    // Identify untested modified non-test functions/methods (0 reachable tests).
    let untested: Vec<&ChangedSymbolInfo> = changed_infos
        .iter()
        .filter(|info| {
            let def = &index.definitions[info.id];
            info.reachable_tests == 0 && is_coverage_gap_candidate(index, def)
        })
        .collect();

    // Sort aggregate tests & filter out test files already covered by individual test defs.
    let mut sorted_tests: Vec<(usize, usize, bool)> = aggregate_tests
        .into_iter()
        .map(|(tid, (possible, hops))| (tid, hops, possible))
        .collect();
    sorted_tests.sort_by_key(|&(tid, hops, possible)| {
        (possible, hops, &index.definitions[tid].location, tid)
    });
    let covered_test_files: BTreeSet<&str> = sorted_tests
        .iter()
        .map(|&(tid, _, _)| index.definitions[tid].location.file.as_str())
        .collect();
    aggregate_test_files.retain(|file, _| !covered_test_files.contains(file.as_str()));

    let (run_commands, omitted_filters) =
        synthesize_commands(workspace, index, &sorted_tests, &aggregate_test_files);

    // Compute overall risk tier (`low` / `medium` / `high`) using certain links
    // so noisy inferred (`possible`) name collisions never falsely trigger high risk.
    let hubs_touched = hub_ids.len();
    let bridges_touched = bridge_ids.len();
    let deleted_certain_used = deleted_symbols
        .iter()
        .filter(|d| d.certain_external_callers > 0)
        .count();
    let deleted_possible_only = deleted_symbols
        .iter()
        .filter(|d| d.certain_external_callers == 0 && d.external_callers > 0)
        .count();
    let certain_external_dependents = blast_items.iter().filter(|b| !b.possible).count();
    let possible_external_dependents = blast_items.len() - certain_external_dependents;
    let untested_hub_or_bridge = untested.iter().any(|u| u.is_hub || u.is_bridge);

    let risk = if deleted_certain_used > 0
        || untested_hub_or_bridge
        || (hubs_touched > 0 && certain_external_dependents >= 5)
        || certain_external_dependents >= 10
        || (bridges_touched > 0 && certain_external_dependents >= 4)
        || (untested.len() >= 3 && certain_external_dependents >= 3)
    {
        RiskTier::High
    } else if deleted_possible_only > 0
        || hubs_touched > 0
        || bridges_touched > 0
        || certain_external_dependents >= 2
        || !untested.is_empty()
        || prod_semantic_churn >= 150
    {
        RiskTier::Medium
    } else {
        RiskTier::Low
    };

    let mut risk_reasons = Vec::<String>::new();
    if deleted_certain_used > 0 {
        risk_reasons.push(format!(
            "{} with external refs",
            plural(deleted_certain_used, "deleted symbol")
        ));
    }
    if deleted_possible_only > 0 {
        risk_reasons.push(format!(
            "{} with possible external refs",
            plural(deleted_possible_only, "deleted symbol")
        ));
    }
    if hubs_touched > 0 {
        risk_reasons.push(plural(hubs_touched, "hub"));
    }
    if bridges_touched > 0 {
        risk_reasons.push(plural(bridges_touched, "bridge"));
    }
    if !untested.is_empty() {
        risk_reasons.push(format!("{} untested", untested.len()));
    }
    if certain_external_dependents > 0 {
        if possible_external_dependents > 0 {
            risk_reasons.push(format!(
                "{} (+{} possible)",
                plural(certain_external_dependents, "external dependent"),
                possible_external_dependents
            ));
        } else {
            risk_reasons.push(plural(certain_external_dependents, "external dependent"));
        }
    } else if possible_external_dependents > 0 {
        risk_reasons.push(plural(
            possible_external_dependents,
            "possible external dependent",
        ));
    }
    let has_reachable_tests = !sorted_tests.is_empty() || !aggregate_test_files.is_empty();
    if risk_reasons.is_empty() {
        if source_files == 0 && test_files > 0 {
            risk_reasons.push("test-only".into());
        } else if semantic_added == 0 && semantic_deleted == 0 {
            risk_reasons.push("no semantic code edits".into());
        } else if has_reachable_tests {
            risk_reasons.push("isolated & tested".into());
        } else {
            risk_reasons.push("isolated".into());
        }
    }

    // 1. Change Header
    let mut file_parts = Vec::new();
    if source_files > 0 {
        file_parts.push(format!("{source_files} source"));
    }
    if test_files > 0 {
        file_parts.push(format!("{test_files} test"));
    }
    if generated_files > 0 {
        file_parts.push(format!("{generated_files} generated"));
    }
    if other_files > 0 {
        file_parts.push(format!("{other_files} other"));
    }
    let files_breakdown = if file_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", file_parts.join(", "))
    };
    let header = vec![format!(
        "Review [{}] · risk: {} ({}) · {}{} · {}",
        scope_label(since),
        risk.as_str(),
        risk_reasons.join(", "),
        plural(file_diffs.len(), "file"),
        files_breakdown,
        format_delta(total_added, total_deleted),
    )];

    // 2. Changed Symbols section
    let total_changed_syms = changed_infos.len() + deleted_symbols.len();
    let mut changed_section = Section::new(
        "changed_symbols",
        format!("Changed symbols · {total_changed_syms}"),
        4,
    );
    for info in &changed_infos {
        let def = &index.definitions[info.id];
        let mut tags = Vec::new();
        if info.is_hub {
            tags.push("hub".to_owned());
        }
        if info.is_bridge {
            match &info.bridge_desc {
                Some(desc) => tags.push(format!("bridge:{desc}")),
                None => tags.push("bridge".to_owned()),
            }
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        let status = if info.is_new { "added" } else { "modified" };
        let line = format!(
            "  {} ({}){tag_str}",
            review_label(def),
            format_delta(info.added, info.deleted)
        );
        let mut value = node(def);
        value["status"] = json!(status);
        value["added"] = json!(info.added);
        value["deleted"] = json!(info.deleted);
        value["hub"] = json!(info.is_hub);
        value["bridge"] = json!(info.is_bridge);
        value["cross_language_bridge"] = json!(info.cross_lang);
        if let Some(desc) = &info.bridge_desc {
            value["bridge_detail"] = json!(desc);
        }
        if let Some(ref g) = graph {
            value["in_degree"] = json!(g.in_deg[info.id]);
            value["caller_files"] = json!(g.caller_files[info.id]);
            value["caller_areas"] = json!(g.caller_areas[info.id]);
            value["possible_in_degree"] = json!(g.possible_in_deg[info.id]);
            value["possible_caller_files"] = json!(g.possible_caller_files[info.id]);
            value["possible_caller_areas"] = json!(g.possible_caller_areas[info.id]);
        }
        value["reachable_tests"] = json!(info.reachable_tests);
        value["tested"] = json!(info.reachable_tests > 0);
        changed_section.push(line, value);
    }
    for del in &deleted_symbols {
        let warn = if del.external_callers > 0 {
            format!(" · ! {}", plural(del.external_callers, "external ref"))
        } else {
            String::new()
        };
        let line = format!(
            "  {} [{}] deleted from {}:{}-{} (-{}){warn}",
            clip_name(&del.name, NAME_BYTES),
            del.kind,
            display_path(&del.file),
            del.old.0,
            del.old.1,
            del.removed_lines
        );
        changed_section.push(
            line,
            json!({
                "name": del.name,
                "kind": del.kind,
                "file": del.file,
                "old_start": del.old.0,
                "old_end": del.old.1,
                "status": "deleted",
                "deleted": del.removed_lines,
                "external_refs": del.external_callers,
                "certain_external_refs": del.certain_external_callers,
                "possible_external_refs": del.external_callers.saturating_sub(del.certain_external_callers),
            }),
        );
    }
    if changed_section.lines.is_empty() {
        changed_section.title = "Changed symbols · none (no semantic symbol edits)".into();
    }

    // 3. Blast Radius section (external callers/dependents grouped by hop)
    let mut hop_breakdown: Vec<String> = by_hop_counts
        .iter()
        .map(|(h, count)| format!("{count} at {h}-hop"))
        .collect();
    if possible_external_dependents > 0 {
        hop_breakdown.push(format!("{possible_external_dependents} possible"));
    }
    let mut blast_title = if blast_items.is_empty() {
        format!("Blast radius (≤{depth} hops) · 0 external dependents")
    } else {
        format!(
            "Blast radius (≤{depth} hops) · {} ({})",
            plural(blast_items.len(), "external dependent"),
            hop_breakdown.join(", ")
        )
    };
    if hubs_touched > 0 || bridges_touched > 0 {
        let mut arch = Vec::new();
        if hubs_touched > 0 {
            arch.push(plural(hubs_touched, "hub"));
        }
        if bridges_touched > 0 {
            arch.push(plural(bridges_touched, "bridge"));
        }
        blast_title.push_str(&format!(" · {}", arch.join(", ")));
    }
    let mut blast_section = Section::new("blast_radius", blast_title, 4);
    for item in &blast_items {
        let (who, dep_json) = match &item.dependent {
            OwnedDependent::Symbol(id) => (
                review_label(&index.definitions[*id]),
                node(&index.definitions[*id]),
            ),
            OwnedDependent::Scope(file) => (
                format!("file scope {}", display_path(file)),
                json!({
                    "kind": "file scope",
                    "file": file,
                    "start": item.location.start,
                    "end": item.location.end,
                }),
            ),
        };
        let mut via_roles = Vec::<&'static str>::new();
        if item.via_deleted {
            via_roles.push("deleted");
        }
        if item.via_hub {
            via_roles.push("hub");
        }
        if item.via_bridge {
            via_roles.push("bridge");
        }
        let role_suffix = if via_roles.is_empty() {
            String::new()
        } else {
            format!(" [{}]", via_roles.join(", "))
        };
        let possible_tag = if item.possible { "possible " } else { "" };
        let line = format!(
            "  [{}-hop] {who} · {possible_tag}{} at {} → {}{role_suffix}",
            item.hop,
            item.relationship,
            item.location,
            clip_name(&item.via_name, NAME_BYTES),
        );
        blast_section.push(
            line,
            json!({
                "hop": item.hop,
                "dependent": dep_json,
                "relationship": item.relationship,
                "at": item.location.to_string(),
                "possible": item.possible,
                "via": item.via_name,
                "via_roles": via_roles,
            }),
        );
    }

    // 4a. Untested changed symbols warning (Coverage gaps)
    let mut untested_section = (!untested.is_empty()).then(|| {
        let mut sec = Section::new(
            "untested_symbols",
            format!(
                "Coverage gaps · {} with 0 reachable tests",
                plural(untested.len(), "untested changed symbol")
            ),
            4,
        );
        for info in &untested {
            let def = &index.definitions[info.id];
            let mut tags = Vec::new();
            if info.is_hub {
                tags.push("hub");
            }
            if info.is_bridge {
                tags.push("bridge");
            }
            let tag_str = if tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", tags.join(", "))
            };
            let line = format!(
                "  ! {} ({}){tag_str} · 0 reachable tests",
                review_label(def),
                format_delta(info.added, info.deleted)
            );
            let mut val = node(def);
            val["added"] = json!(info.added);
            val["deleted"] = json!(info.deleted);
            val["hub"] = json!(info.is_hub);
            val["bridge"] = json!(info.is_bridge);
            sec.push(line, val);
        }
        sec
    });

    // 4b. Reachable Tests & Runnable Commands sections
    let total_tests = sorted_tests.len() + aggregate_test_files.len();
    let mut tests_section = Section::new(
        "tests",
        if total_tests == 0 {
            "Tests · none reach changed symbols through indexed links".into()
        } else {
            format!("Tests · {total_tests} reachable")
        },
        3,
    );
    for &(tid, hops, possible) in &sorted_tests {
        let def = &index.definitions[tid];
        let hop_text = if hops == 0 {
            "modified test".to_owned()
        } else {
            plural(hops, "hop")
        };
        let poss = if possible { "possible · " } else { "" };
        let mut val = node(def);
        val["hops"] = json!(hops);
        val["possible"] = json!(possible);
        tests_section.push(format!("  {} · {poss}{hop_text}", review_label(def)), val);
    }
    for (file, hit) in &aggregate_test_files {
        let note = hit
            .note
            .as_deref()
            .map(|w| format!(" ({w})"))
            .unwrap_or_default();
        let poss = if hit.possible { "possible · " } else { "" };
        let hop_text = if hit.hops == 0 {
            "modified test".to_owned()
        } else {
            plural(hit.hops, "hop")
        };
        let mut val = json!({
            "file": file,
            "kind": "test file",
            "at": hit.at.to_string(),
            "hops": hit.hops,
            "possible": hit.possible,
        });
        if let Some(w) = &hit.note {
            val["note"] = json!(w);
        }
        tests_section.push(
            format!(
                "  {} · test file at {}{note} · {poss}{hop_text}",
                display_path(file),
                hit.at
            ),
            val,
        );
    }

    let commands_section = (!run_commands.is_empty()).then(|| {
        let title = if omitted_filters > 0 {
            format!("Run · first {FILTERS} tests per command, {omitted_filters} more not included")
        } else {
            "Run".into()
        };
        let mut sec = Section::new("commands", title, 2);
        for cmd in &run_commands {
            sec.push(format!("  {cmd}"), json!(cmd));
        }
        sec
    });

    // 5. Compact Semantic Diff Summary
    let mut diff_section = Section::new(
        "diff_summary",
        format!("Diff summary · {}", plural(file_diffs.len(), "file")),
        3,
    );
    // Order: source files first, test files, other, generated/lockfiles last.
    let mut ordered_diffs: Vec<&FileDiff> = file_diffs.iter().collect();
    ordered_diffs.sort_by_key(|d| {
        let cat = classify_file(index, &d.path, d.added + d.deleted);
        let fold_rank = usize::from(d.is_pure_rename() || d.is_whitespace_only());
        (
            cat,
            fold_rank,
            Reverse(d.semantic_added + d.semantic_deleted),
            &d.path,
        )
    });
    for diff in ordered_diffs {
        let cat = classify_file(index, &diff.path, diff.added + diff.deleted);
        let shown_path = display_path(&diff.path);
        let (line, val) = if diff.is_pure_rename() {
            let old = diff.old_path.as_deref().unwrap_or("");
            (
                format!("  {} → {shown_path} · pure rename", display_path(old)),
                json!({
                    "file": diff.path,
                    "old_file": old,
                    "category": cat.as_str(),
                    "status": "pure_rename",
                    "folded": true,
                }),
            )
        } else if cat == FileCategory::Generated {
            let kind = if is_lockfile_path(&diff.path) {
                "lockfile"
            } else {
                "generated"
            };
            (
                format!(
                    "  {shown_path} · {kind} folded ({})",
                    format_delta(diff.added, diff.deleted)
                ),
                json!({
                    "file": diff.path,
                    "category": cat.as_str(),
                    "status": format!("{kind}_folded"),
                    "added": diff.added,
                    "deleted": diff.deleted,
                    "folded": true,
                }),
            )
        } else if diff.is_whitespace_only() {
            (
                format!(
                    "  {shown_path} · whitespace/indent only ({}, {} folded)",
                    format_delta(diff.added, diff.deleted),
                    plural(diff.whitespace_hunks, "hunk"),
                ),
                json!({
                    "file": diff.path,
                    "category": cat.as_str(),
                    "status": "whitespace_only",
                    "added": diff.added,
                    "deleted": diff.deleted,
                    "whitespace_hunks": diff.whitespace_hunks,
                    "folded": true,
                }),
            )
        } else if diff.binary {
            (
                format!("  {shown_path} · binary"),
                json!({
                    "file": diff.path,
                    "category": cat.as_str(),
                    "status": "binary",
                }),
            )
        } else if diff.deleted_file {
            (
                format!("  {shown_path} · deleted (-{})", diff.deleted),
                json!({
                    "file": diff.path,
                    "category": cat.as_str(),
                    "status": "deleted",
                    "added": 0,
                    "deleted": diff.deleted,
                }),
            )
        } else if diff.hunks.is_empty() && diff.mode_change {
            (
                format!("  {shown_path} · mode change"),
                json!({
                    "file": diff.path,
                    "category": cat.as_str(),
                    "status": "mode_change",
                }),
            )
        } else {
            let ranges = diff.semantic_ranges();
            let ptr = if ranges.is_empty() {
                diff.hunks
                    .iter()
                    .find(|h| !h.whitespace_only)
                    .map(|h| format!("L{}", h.deleted_after.max(1)))
                    .unwrap_or_default()
            } else {
                format_line_ranges(&ranges)
            };
            let hint = diff
                .hunks
                .iter()
                .filter(|h| !h.whitespace_only)
                .find_map(|h| h.context_hint.as_deref())
                .map(|h| format!(" ({})", clip_name(h, 40)))
                .unwrap_or_default();
            let ws_note = if diff.whitespace_hunks > 0 {
                format!(", {} ws folded", plural(diff.whitespace_hunks, "hunk"))
            } else {
                String::new()
            };
            let (prefix, status) = if let Some(old) = &diff.old_path {
                (
                    format!("{} → {shown_path} · renamed", display_path(old)),
                    "renamed",
                )
            } else if diff.new_file {
                (
                    format!(
                        "{shown_path} · {}",
                        if diff.untracked { "untracked" } else { "added" }
                    ),
                    "added",
                )
            } else {
                (shown_path.into_owned(), "modified")
            };
            let loc_part = if ptr.is_empty() {
                String::new()
            } else {
                format!(" · {ptr}{hint}")
            };
            let line = format!(
                "  {prefix} ({}){loc_part}{ws_note}",
                format_delta(diff.semantic_added, diff.semantic_deleted),
            );
            let mut val = json!({
                "file": diff.path,
                "category": cat.as_str(),
                "status": status,
                "added": diff.added,
                "deleted": diff.deleted,
                "semantic_added": diff.semantic_added,
                "semantic_deleted": diff.semantic_deleted,
                "whitespace_hunks_folded": diff.whitespace_hunks,
                "ranges": ranges.iter().map(|&(s, e)| json!([s, e])).collect::<Vec<_>>(),
            });
            if let Some(old) = &diff.old_path {
                val["old_file"] = json!(old);
            }
            (line, val)
        };
        diff_section.push(line, val);
    }

    // Assemble sections & priority order (Coverage gaps > Changed symbols > Blast radius > Run/Tests > Diff summary).
    let mut sections = Vec::<Section>::new();
    let idx_changed = sections.len();
    sections.push(changed_section);
    let idx_blast = sections.len();
    sections.push(blast_section);
    let idx_untested = untested_section.take().map(|sec| {
        let i = sections.len();
        sections.push(sec);
        i
    });
    let idx_tests = sections.len();
    sections.push(tests_section);
    let idx_commands = commands_section.map(|sec| {
        let i = sections.len();
        sections.push(sec);
        i
    });
    let idx_diff = sections.len();
    sections.push(diff_section);

    let mut order = Vec::with_capacity(sections.len());
    if let Some(i) = idx_untested {
        order.push(i);
    }
    order.push(idx_changed);
    order.push(idx_blast);
    if let Some(i) = idx_commands {
        order.push(i);
    }
    order.push(idx_tests);
    order.push(idx_diff);

    // 6. Notes & Footer
    let total_beyond = blast_walk.beyond + del_walk.as_ref().map_or(0, |w| w.beyond);
    let total_fanned = blast_walk.fanned.len() + del_walk.as_ref().map_or(0, |w| w.fanned.len());
    let any_full = blast_walk.full || del_walk.as_ref().is_some_and(|w| w.full);
    let mut footer = Vec::<String>::new();
    if total_beyond > 0 {
        footer.push(format!(
            "Depth limit: {} past {}. Raise --depth (up to {MAX_DEPTH}) to follow them.",
            plural(total_beyond, "more dependent"),
            plural(depth, "hop")
        ));
    }
    if total_fanned > 0 {
        footer.push(format!(
            "Fan-out cap applied to {}.",
            plural(total_fanned, "symbol")
        ));
    }
    extra_notes.sort();
    extra_notes.dedup();
    footer.extend(extra_notes.clone());

    let next_line = format!(
        "Next: {} expand FILE NAME, map --explain NAME or test --affected",
        workspace.invocation().files
    );
    footer.push(next_line.clone());

    let shown = fit_sections(&header, &sections, &footer, &order, budget);
    let referenced_files = collect_section_files(&sections, &shown);

    if as_json {
        let (scope, base) = scope_json(since);
        let mut object = Map::new();
        object.insert("scope".into(), json!(scope));
        if let Some(base) = base {
            object.insert("base".into(), base);
        }
        object.insert("depth".into(), json!(depth));
        object.insert("risk".into(), json!(risk.as_str()));
        object.insert("risk_reasons".into(), json!(risk_reasons));
        object.insert(
            "files".into(),
            json!({
                "total": file_diffs.len(),
                "source": source_files,
                "test": test_files,
                "generated": generated_files,
                "other": other_files,
            }),
        );
        object.insert(
            "lines".into(),
            json!({
                "added": total_added,
                "deleted": total_deleted,
                "semantic_added": semantic_added,
                "semantic_deleted": semantic_deleted,
            }),
        );
        object.insert(
            "blast_radius_summary".into(),
            json!({
                "total": blast_items.len(),
                "certain": certain_external_dependents,
                "possible": possible_external_dependents,
                "by_hop": by_hop_counts.iter().map(|(h, c)| (h.to_string(), json!(c))).collect::<Map<_, _>>(),
                "beyond_depth": total_beyond,
                "hubs_touched": hubs_touched,
                "bridges_touched": bridges_touched,
            }),
        );
        for key in [
            "changed_symbols",
            "blast_radius",
            "untested_symbols",
            "tests",
            "commands",
            "diff_summary",
        ] {
            object.insert(key.into(), json!([]));
        }
        let mut omitted = Map::new();
        for (section, &count) in sections.iter().zip(&shown) {
            if let Some(Value::Array(arr)) = object.get_mut(section.key) {
                arr.extend_from_slice(&section.values[..count]);
            }
            let total = section.lines.len() + section.unlisted;
            let missing = total.saturating_sub(count);
            if missing > 0 {
                let prev = omitted
                    .get(section.key)
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                omitted.insert(section.key.into(), json!(prev + missing as u64));
            }
        }
        let capped = any_full || total_fanned > 0 || !omitted.is_empty();
        object.insert("notes".into(), json!(extra_notes));
        object.insert("next".into(), json!(next_line));
        object.insert("omitted".into(), Value::Object(omitted));
        object.insert("capped".into(), Value::Bool(capped));
        return Ok((
            format!("{}\n", serde_json::to_string(&object)?),
            referenced_files,
        ));
    }

    let mut report = Report::new(budget);
    render_sections(&header, &sections, &footer, &shown, &mut |line| {
        report.line(line);
    });
    Ok((report.into_string(), referenced_files))
}

// ---------------------------------------------------------------------------
// Budgeted section fitting (mirrors `map::fit` / `map::render`)

fn render_sections(
    header: &[String],
    sections: &[Section],
    footer: &[String],
    shown: &[usize],
    sink: &mut dyn FnMut(&str),
) {
    for line in header {
        sink(line);
    }
    let mut hidden = Vec::new();
    for (section, &count) in sections.iter().zip(shown) {
        let total = section.lines.len() + section.unlisted;
        if count == 0 && total > 0 {
            let heading = section.title.split(" · ").next().unwrap_or_default();
            hidden.push(format!("{heading} ({total})"));
            continue;
        }
        sink(&section.title);
        for line in &section.lines[..count] {
            sink(line);
        }
        if count < total {
            sink(&format!("  … +{} more", total - count));
        }
    }
    if !hidden.is_empty() {
        sink(&format!(
            "Not shown: {} (raise --budget)",
            hidden.join(", ")
        ));
    }
    for line in footer {
        sink(line);
    }
}

fn fit_sections(
    header: &[String],
    sections: &[Section],
    footer: &[String],
    order: &[usize],
    budget: usize,
) -> Vec<usize> {
    let cap = budget.saturating_sub(RESERVE);
    let grow = |section: usize, shown: &mut Vec<usize>| {
        if shown[section] >= sections[section].lines.len() {
            return false;
        }
        shown[section] += 1;
        let mut size = 0usize;
        render_sections(header, sections, footer, shown, &mut |line| {
            size += line.len() + 1;
        });
        if size > cap {
            shown[section] -= 1;
        }
        size <= cap
    };
    let mut shown = vec![0usize; sections.len()];
    let rounds = |limit: &dyn Fn(&Section) -> usize, shown: &mut Vec<usize>| loop {
        let mut progress = false;
        for &section in order {
            if shown[section] < limit(&sections[section]) {
                progress |= grow(section, shown);
            }
        }
        if !progress {
            break;
        }
    };
    rounds(&|section| section.floor, &mut shown);
    rounds(&|_| usize::MAX, &mut shown);
    shown
}

// ---------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as ProcessCommand;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let out = ProcessCommand::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("git should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, body).unwrap();
        }
    }

    fn init_polyglot_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Tester"]);
        git(root, &["config", "user.email", "tester@example.com"]);

        write_files(
            root,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "Cargo.lock",
                    "# This file is automatically @generated by Cargo.\nversion = 3\n\n[[package]]\nname = \"shop\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub mod pricing;\npub mod checkout;\npub mod api;\npub mod formatting;\npub mod moved;\n",
                ),
                (
                    "src/pricing.rs",
                    concat!(
                        "pub fn compute_tax(cents: i64) -> i64 {\n",
                        "    cents * 10 / 100\n",
                        "}\n\n",
                        "pub fn apply_discount(cents: i64, pct: i64) -> i64 {\n",
                        "    cents - (cents * pct / 100)\n",
                        "}\n\n",
                        "#[cfg(test)]\n",
                        "mod tests {\n",
                        "    use super::*;\n",
                        "    #[test]\n",
                        "    fn test_compute_tax() {\n",
                        "        assert_eq!(compute_tax(100), 10);\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/checkout.rs",
                    concat!(
                        "use crate::pricing::compute_tax;\n\n",
                        "pub fn checkout_total(subtotal: i64) -> i64 {\n",
                        "    subtotal + compute_tax(subtotal)\n",
                        "}\n",
                    ),
                ),
                (
                    "src/api.rs",
                    concat!(
                        "use crate::checkout::checkout_total;\n\n",
                        "pub fn handle_checkout(subtotal: i64) -> i64 {\n",
                        "    checkout_total(subtotal)\n",
                        "}\n",
                    ),
                ),
                (
                    "src/formatting.rs",
                    "pub fn fmt_cents(c: i64) -> String {\n    format!(\"{c}\")\n}\n",
                ),
                (
                    "src/moved.rs",
                    "pub fn stable_helper(x: i64) -> i64 {\n    x + 1\n}\n",
                ),
                (
                    "frontend/orders.ts",
                    concat!(
                        "export async function fetchOrders() {\n",
                        "  const res = await fetch('/api/orders');\n",
                        "  return res.json();\n",
                        "}\n",
                    ),
                ),
                (
                    "backend/orders.py",
                    concat!(
                        "from fastapi import APIRouter\n",
                        "router = APIRouter()\n\n",
                        "@router.get('/api/orders')\n",
                        "def list_orders():\n",
                        "    return db.execute('SELECT id FROM purchase_orders')\n",
                    ),
                ),
                (
                    "db/schema.sql",
                    "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
                ),
                ("tests/__snapshots__/ui.snap", "line 1\nline 2\nline 3\n"),
            ],
        );
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial"]);
        dir
    }

    #[cfg(unix)]
    #[test]
    fn untracked_paths_are_read_as_git_shows_them_without_following_links() {
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| dir.path().join(name);
        let shape = |name: &str| untracked_shape(&at(name)).map(|u| (u.binary, u.lines));
        let mut late_nul = vec![b'x'; 8192];
        late_nul.extend(b"\0\n");
        let texts: [(&str, Vec<u8>); 6] = [
            ("empty", Vec::new()),
            ("crlf", b"a\r\nb".to_vec()),
            ("blank_end", b"a\n\n".to_vec()),
            ("late_nul", late_nul),
            // Longer than one 64 KiB read, so lines are counted across reads.
            ("long", "line\n".repeat(20_000).into_bytes()),
            (
                "no_end",
                format!("{}tail", "x\n".repeat(40_000)).into_bytes(),
            ),
        ];
        for (name, bytes) in &texts {
            fs::write(at(name), bytes).unwrap();
            let lines = String::from_utf8_lossy(bytes).lines().count();
            assert_eq!(shape(name), Some((false, lines)), "{name}");
        }
        fs::write(at("early_nul"), b"a\n\0b\n").unwrap();
        assert_eq!(shape("early_nul"), Some((true, 0)));
        let made = std::process::Command::new("mkfifo")
            .arg(at("pipe"))
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(shape("pipe"), None);
        // A symlink is one line, its target, and is never followed.
        std::os::unix::fs::symlink(at("pipe"), at("to_pipe")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", at("to_zero")).unwrap();
        std::os::unix::fs::symlink(at("long"), at("to_long")).unwrap();
        for link in ["to_pipe", "to_zero", "to_long"] {
            assert_eq!(shape(link), Some((false, 1)), "{link}");
        }
    }

    #[test]
    fn review_reports_blast_radius_untested_gap_cross_lang_and_folded_noise() {
        let dir = init_polyglot_repo();
        let root = dir.path();

        // 1. Modify tested function `compute_tax` (has 1-hop caller `checkout_total`,
        //    2-hop caller `handle_checkout`, and test `test_compute_tax`), AND
        //    modify untested function `apply_discount` (0 reachable tests!).
        fs::write(
            root.join("src/pricing.rs"),
            concat!(
                "pub fn compute_tax(cents: i64) -> i64 {\n",
                "    // updated tax rate\n",
                "    cents * 12 / 100\n",
                "}\n\n",
                "pub fn apply_discount(cents: i64, pct: i64) -> i64 {\n",
                "    let clamped = pct.clamp(0, 100);\n",
                "    cents - (cents * clamped / 100)\n",
                "}\n\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn test_compute_tax() {\n",
                "        assert_eq!(compute_tax(100), 12);\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        // 2. Modify cross-language Python HTTP route handler `list_orders`
        //    (called by TS `fetchOrders` via possible HTTP route!).
        fs::write(
            root.join("backend/orders.py"),
            concat!(
                "from fastapi import APIRouter\n",
                "router = APIRouter()\n\n",
                "@router.get('/api/orders')\n",
                "def list_orders():\n",
                "    # include status\n",
                "    return db.execute('SELECT id, status FROM purchase_orders')\n",
            ),
        )
        .unwrap();

        // 3. Pure whitespace edit in `src/formatting.rs` — must be skipped from
        //    Changed symbols and folded in Diff summary!
        fs::write(
            root.join("src/formatting.rs"),
            "pub fn fmt_cents(c: i64) -> String {\n        format!(\"{c}\")\n}\n\n",
        )
        .unwrap();

        // 4. Lockfile + generated snapshot edits — must be folded & skipped from symbols.
        fs::write(
            root.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\nversion = 3\n\n[[package]]\nname = \"shop\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/__snapshots__/ui.snap"),
            "line 1\nline 2 updated\nline 3\nline 4\n",
        )
        .unwrap();

        // 5. Pure rename `src/moved.rs` -> `src/relocated.rs`.
        git(root, &["mv", "src/moved.rs", "src/relocated.rs"]);

        let ws = Workspace::discover(Some(root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let since = Since::resolve(&ws, false, None).unwrap();

        let text = render_review(&ws, &index, &since, 2, 4096, false).unwrap();
        // Determinism check.
        assert_eq!(
            text,
            render_review(&ws, &index, &since, 2, 4096, false).unwrap()
        );
        assert!(text.len() <= 4096, "exceeded 4096 bytes:\n{text}");

        // Header checks.
        assert!(text.contains("Review [HEAD]"), "{text}");
        assert!(text.contains("source"), "{text}");
        assert!(text.contains("generated"), "{text}");
        assert!(
            text.contains("risk: medium") || text.contains("risk: high"),
            "{text}"
        );

        // Changed symbols: semantic edits present, whitespace/generated/rename absent.
        assert!(text.contains("compute_tax"), "{text}");
        assert!(text.contains("apply_discount"), "{text}");
        assert!(text.contains("list_orders"), "{text}");
        assert!(text.contains("bridge:"), "{text}");
        assert!(!text.contains("fmt_cents [function]"), "{text}");
        assert!(!text.contains("stable_helper [function]"), "{text}");

        // Blast radius: 1-hop & 2-hop Rust callers + cross-language possible HTTP route
        // (without redundant file-scope import lines when the file's caller is shown).
        assert!(
            text.contains("[1-hop]") && text.contains("checkout_total"),
            "{text}"
        );
        assert!(!text.contains("file scope src/checkout.rs"), "{text}");
        assert!(
            text.contains("[2-hop]") && text.contains("handle_checkout"),
            "{text}"
        );
        assert!(
            text.contains("fetchOrders") && text.contains("possible HTTP route"),
            "{text}"
        );

        // Coverage gap: `apply_discount` explicitly flagged as 0 reachable tests;
        // `compute_tax` is covered by `test_compute_tax` and NOT in untested!
        assert!(text.contains("Coverage gaps"), "{text}");
        assert!(text.contains("! pricing::apply_discount"), "{text}");
        assert!(!text.contains("! pricing::compute_tax"), "{text}");
        assert!(text.contains("test_compute_tax"), "{text}");
        assert!(text.contains("cargo test"), "{text}");

        // Diff summary folds lockfile, snapshot, whitespace, and pure rename cleanly.
        assert!(text.contains("Cargo.lock · lockfile folded"), "{text}");
        assert!(text.contains("ui.snap · generated folded"), "{text}");
        assert!(
            text.contains("formatting.rs · whitespace/indent only"),
            "{text}"
        );
        assert!(
            text.contains("src/moved.rs → src/relocated.rs · pure rename"),
            "{text}"
        );

        // Footer contract.
        assert!(
            text.contains("Next: justless ")
                && text.contains("expand FILE NAME, map --explain NAME or test --affected"),
            "{text}"
        );

        // JSON dossier check.
        let json_str = render_review(&ws, &index, &since, 2, 4096, true).unwrap();
        let dossier: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(dossier["scope"], "HEAD");
        assert!(dossier["files"]["generated"].as_u64().unwrap() >= 2);
        let untested_names: Vec<&str> = dossier["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert!(
            untested_names.iter().any(|n| n.ends_with("apply_discount")),
            "{untested_names:?}"
        );
        assert!(
            !untested_names.iter().any(|n| n.ends_with("compute_tax")),
            "{untested_names:?}"
        );
        let blast = dossier["blast_radius"].as_array().unwrap();
        assert!(
            blast.iter().any(|b| b["hop"] == 1
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("checkout_total"))),
            "{blast:#?}"
        );
        assert!(
            blast.iter().any(|b| b["hop"] == 2
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("handle_checkout"))),
            "{blast:#?}"
        );
        assert!(
            blast.iter().any(|b| b["possible"] == true
                && b["relationship"] == "HTTP route"
                && b["dependent"]["name"] == "fetchOrders"),
            "{blast:#?}"
        );
        assert!(
            dossier["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("cargo test")),
            "{dossier:#}"
        );

        // Strict `--max-bytes` / `--budget` enforcement across tight ceilings.
        for cap in [256usize, 512, 900] {
            let bounded = render_review(&ws, &index, &since, 2, cap, false).unwrap();
            assert!(
                bounded.len() <= cap,
                "budget {cap} exceeded: {} bytes\n{bounded}",
                bounded.len()
            );
        }
    }

    #[test]
    fn review_base_ref_and_clean_tree_handling() {
        let dir = init_polyglot_repo();
        let root = dir.path();

        // Clean tree on main: reports nothing changed + valid JSON dossier.
        let ws = Workspace::discover(Some(root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let head_since = Since::resolve(&ws, false, None).unwrap();
        let clean_txt = render_review(&ws, &index, &head_since, 2, 4096, false).unwrap();
        assert!(clean_txt.contains("No changed files"), "{clean_txt}");
        let clean_json: Value =
            serde_json::from_str(&render_review(&ws, &index, &head_since, 2, 4096, true).unwrap())
                .unwrap();
        assert_eq!(clean_json["risk"], "low");
        assert_eq!(clean_json["files"]["total"], 0);

        // Commit a change on a feature branch, keeping working tree completely clean!
        git(root, &["checkout", "-b", "feat/tax-update"]);
        fs::write(
            root.join("src/pricing.rs"),
            concat!(
                "pub fn compute_tax(cents: i64) -> i64 {\n",
                "    cents * 15 / 100\n",
                "}\n\n",
                "pub fn apply_discount(cents: i64, pct: i64) -> i64 {\n",
                "    cents - (cents * pct / 100)\n",
                "}\n\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn test_compute_tax() {\n",
                "        assert_eq!(compute_tax(100), 15);\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        git(root, &["commit", "-am", "bump tax rate"]);

        let index = Index::open(&ws).unwrap();
        let base_since = Since::resolve(&ws, false, Some("main")).unwrap();
        let branch_txt = render_review(&ws, &index, &base_since, 2, 4096, false).unwrap();
        assert!(branch_txt.contains("Review [base main @"), "{branch_txt}");
        assert!(branch_txt.contains("compute_tax"), "{branch_txt}");
        assert!(branch_txt.contains("checkout_total"), "{branch_txt}");
        assert!(branch_txt.contains("handle_checkout"), "{branch_txt}");
        assert!(branch_txt.contains("test_compute_tax"), "{branch_txt}");
        // Only `compute_tax` (which IS tested) changed -> no coverage gap!
        assert!(!branch_txt.contains("Coverage gaps"), "{branch_txt}");

        let branch_json: Value =
            serde_json::from_str(&render_review(&ws, &index, &base_since, 2, 4096, true).unwrap())
                .unwrap();
        assert_eq!(branch_json["scope"], "base:main");
        assert_eq!(branch_json["base"]["ref"], "main");
        assert_eq!(branch_json["untested_symbols"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn review_cli_validates_depth_and_max_bytes_alias() {
        let cmd = command();
        let m = cmd
            .clone()
            .try_get_matches_from([
                "review",
                "--base",
                "main",
                "--depth",
                "3",
                "--max-bytes",
                "1024",
                "--json",
            ])
            .unwrap();
        assert_eq!(m.value_of("base"), Some("main"));
        assert_eq!(m.value_of("depth"), Some("3"));
        assert_eq!(m.value_of("budget"), Some("1024"));
        assert!(m.is_present("json"));

        // `--staged` and `--base` conflict.
        assert!(
            cmd.clone()
                .try_get_matches_from(["review", "--base", "main", "--staged"])
                .is_err()
        );
    }

    #[test]
    fn review_flags_hub_high_risk_deleted_external_refs_and_python_indent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Tester"]);
        git(root, &["config", "user.email", "tester@example.com"]);

        write_files(
            root,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"hubapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub mod core;\npub mod billing;\npub mod shipping;\n",
                ),
                (
                    "src/core/mod.rs",
                    concat!(
                        "pub fn normalize(v: i64) -> i64 {\n",
                        "    v.max(0)\n",
                        "}\n\n",
                        "pub fn legacy_calc(v: i64) -> i64 {\n",
                        "    v + 1\n",
                        "}\n",
                    ),
                ),
                (
                    "src/billing/mod.rs",
                    concat!(
                        "use crate::core::{normalize, legacy_calc};\n",
                        "pub fn bill(v: i64) -> i64 { normalize(v) + legacy_calc(v) }\n",
                    ),
                ),
                (
                    "src/shipping/mod.rs",
                    concat!(
                        "use crate::core::normalize;\n",
                        "pub fn ship(v: i64) -> i64 { normalize(v) * 2 }\n",
                    ),
                ),
                (
                    "scripts/worker.py",
                    concat!(
                        "def run_job(flag):\n",
                        "    if flag:\n",
                        "        return 1\n",
                        "    return 2\n",
                    ),
                ),
            ],
        );
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "init"]);

        // Modify multi-area hub `normalize` (0 tests!) AND delete `legacy_calc` (still called by `bill`!)
        fs::write(
            root.join("src/core/mod.rs"),
            "pub fn normalize(v: i64) -> i64 {\n    v.clamp(0, 1000)\n}\n",
        )
        .unwrap();
        // Change Python indentation — indent-significant, MUST NOT fold as whitespace-only!
        fs::write(
            root.join("scripts/worker.py"),
            concat!(
                "def run_job(flag):\n",
                "    if flag:\n",
                "        return 1\n",
                "        return 2\n",
            ),
        )
        .unwrap();

        let ws = Workspace::discover(Some(root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let since = Since::resolve(&ws, false, None).unwrap();

        let text = render_review(&ws, &index, &since, 2, 4096, false).unwrap();
        assert!(text.contains("risk: high"), "{text}");
        assert!(text.contains("[hub"), "{text}");
        assert!(text.contains("legacy_calc"), "{text}");
        assert!(text.contains("deleted from src/core/mod.rs"), "{text}");
        assert!(text.contains("! core::normalize"), "{text}");
        assert!(text.contains("run_job"), "{text}");
        assert!(!text.contains("[file]"), "{text}");
        assert!(
            !text.contains("worker.py · whitespace/indent only"),
            "{text}"
        );
    }

    fn init_git_repo(files: &[(&str, &str)]) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main"]);
        git(&root, &["config", "user.name", "Tester"]);
        git(&root, &["config", "user.email", "tester@example.com"]);
        write_files(&root, files);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-m", "init"]);
        (dir, root)
    }

    fn review_json_and_text(root: &Path, depth: usize) -> (Value, String) {
        let ws = Workspace::discover(Some(root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let since = Since::resolve(&ws, false, None).unwrap();
        let text = render_review(&ws, &index, &since, depth, 8192, false).unwrap();
        let json_str = render_review(&ws, &index, &since, depth, 8192, true).unwrap();
        let dossier: Value = serde_json::from_str(&json_str).unwrap();
        (dossier, text)
    }

    #[test]
    fn review_deleted_symbols_track_exact_per_symbol_external_callers_and_blast_edges() {
        let (_dir, root) = init_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"delapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod core;\npub mod solo;\npub mod mixed;\npub mod other;\npub mod api;\n",
            ),
            (
                "src/core.rs",
                concat!(
                    "pub fn keep(v: i64) -> i64 {\n",
                    "    v\n",
                    "}\n\n",
                    "pub fn gone_used(v: i64) -> i64 {\n",
                    "    v + 1\n",
                    "}\n\n",
                    "pub fn gone_unused(v: i64) -> i64 {\n",
                    "    v + 2\n",
                    "}\n",
                ),
            ),
            (
                "src/other.rs",
                "pub fn unrelated(v: i64) -> i64 {\n    v * 3\n}\n",
            ),
            (
                "src/solo.rs",
                concat!(
                    "use crate::core::gone_used;\n\n",
                    "pub fn only_calls_gone(v: i64) -> i64 {\n",
                    "    gone_used(v)\n",
                    "}\n",
                ),
            ),
            (
                "src/mixed.rs",
                concat!(
                    "use crate::core::gone_used;\n",
                    "use crate::other::unrelated;\n\n",
                    "pub fn calls_both(v: i64) -> i64 {\n",
                    "    let a = unrelated(v);\n",
                    "    let b = gone_used(v);\n",
                    "    a + b\n",
                    "}\n",
                ),
            ),
            (
                "src/api.rs",
                concat!(
                    "use crate::solo::only_calls_gone;\n\n",
                    "pub fn endpoint(v: i64) -> i64 {\n",
                    "    only_calls_gone(v)\n",
                    "}\n",
                ),
            ),
        ]);

        // Delete BOTH `gone_used` (called externally by `only_calls_gone` with 0 other
        // outgoing edges AND `calls_both` which also calls `unrelated`) and `gone_unused`.
        fs::write(
            root.join("src/core.rs"),
            "pub fn keep(v: i64) -> i64 {\n    v\n}\n",
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        assert_eq!(dossier["risk"], "high", "{text}");

        // Exact per-deleted-symbol external caller counts: 2 for `gone_used`, 0 for `gone_unused`.
        let changed = dossier["changed_symbols"].as_array().unwrap();
        let del_used = changed
            .iter()
            .find(|s| s["status"] == "deleted" && s["name"] == "gone_used")
            .unwrap_or_else(|| panic!("missing gone_used in {changed:#?}"));
        let del_unused = changed
            .iter()
            .find(|s| s["status"] == "deleted" && s["name"] == "gone_unused")
            .unwrap_or_else(|| panic!("missing gone_unused in {changed:#?}"));
        assert_eq!(del_used["external_refs"], 2, "{del_used:#}");
        assert_eq!(del_used["certain_external_refs"], 2, "{del_used:#}");
        assert_eq!(del_unused["external_refs"], 0, "{del_unused:#}");
        assert_eq!(del_unused["certain_external_refs"], 0, "{del_unused:#}");

        let blast = dossier["blast_radius"].as_array().unwrap();
        // 1. Caller with ZERO other outgoing edges is still surfaced with real call site & target!
        let solo_hit = blast
            .iter()
            .find(|b| {
                b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("only_calls_gone"))
            })
            .unwrap_or_else(|| panic!("only_calls_gone dropped from blast_radius: {blast:#?}"));
        assert_eq!(solo_hit["hop"], 1, "{solo_hit:#}");
        assert_eq!(solo_hit["relationship"], "call", "{solo_hit:#}");
        assert_eq!(solo_hit["at"], "src/solo.rs:4", "{solo_hit:#}");
        assert_eq!(solo_hit["via"], "core::gone_used", "{solo_hit:#}");
        assert_eq!(solo_hit["possible"], false, "{solo_hit:#}");
        assert!(
            solo_hit["via_roles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "deleted"),
            "{solo_hit:#}"
        );

        // 2. Caller that ALSO calls `unrelated` points at the exact `gone_used` line (line 6),
        //    NOT `unrelated` (line 5) and NEVER self-depends (`via == calls_both`).
        let mixed_hit = blast
            .iter()
            .find(|b| {
                b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("calls_both"))
            })
            .unwrap_or_else(|| panic!("calls_both missing from blast_radius: {blast:#?}"));
        assert_eq!(mixed_hit["hop"], 1, "{mixed_hit:#}");
        assert_eq!(mixed_hit["relationship"], "call", "{mixed_hit:#}");
        assert_eq!(mixed_hit["at"], "src/mixed.rs:6", "{mixed_hit:#}");
        assert_eq!(mixed_hit["via"], "core::gone_used", "{mixed_hit:#}");
        assert_eq!(mixed_hit["possible"], false, "{mixed_hit:#}");

        // 3. Transitive 2-hop caller of deleted symbol's caller appears at hop 2.
        let api_hit = blast
            .iter()
            .find(|b| {
                b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("endpoint"))
            })
            .unwrap_or_else(|| panic!("2-hop endpoint missing from blast_radius: {blast:#?}"));
        assert_eq!(api_hit["hop"], 2, "{api_hit:#}");
        assert_eq!(api_hit["via"], "solo::only_calls_gone", "{api_hit:#}");

        // Never fabricate self-dependencies (`via == dependent.name`).
        for item in blast {
            let dep_name = item["dependent"]["name"].as_str().unwrap_or("");
            let via = item["via"].as_str().unwrap_or("");
            assert_ne!(dep_name, via, "self-dependency fabricated: {item:#}");
        }
    }

    #[test]
    fn review_js_barrel_coverage_does_not_mask_untested_sibling_file() {
        let (_dir, root) = init_git_repo(&[
            ("package.json", r#"{"devDependencies":{"vitest":"2.0.0"}}"#),
            (
                "src/tax.ts",
                "export function compute(x: number): number {\n  return x * 0.1;\n}\n",
            ),
            (
                "src/other.ts",
                "export function compute(x: number): number {\n  return x * 0.2;\n}\n",
            ),
            (
                "src/orphan.ts",
                "export function orphanWork(x: number): number {\n  return x + 1;\n}\n",
            ),
            ("src/index.ts", "export { compute } from './tax';\n"),
            (
                "src/tax.test.ts",
                concat!(
                    "import { describe, it, expect } from 'vitest';\n",
                    "import { compute } from './index';\n",
                    "describe('tax', () => {\n",
                    "  it('computes', () => {\n",
                    "    expect(compute(100)).toBe(10);\n",
                    "  });\n",
                    "});\n",
                ),
            ),
        ]);

        // Edit BOTH tested `src/tax.ts` (reached via barrel `src/index.ts`) AND
        // completely untested sibling `src/orphan.ts`.
        fs::write(
            root.join("src/tax.ts"),
            "export function compute(x: number): number {\n  return x * 0.15;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/orphan.ts"),
            "export function orphanWork(x: number): number {\n  return x + 2;\n}\n",
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        let untested_names: Vec<&str> = dossier["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert!(
            untested_names.contains(&"orphanWork"),
            "untested sibling JS/TS file was falsely masked:\n{text}\n{dossier:#}"
        );
        assert!(
            !untested_names.contains(&"compute"),
            "barrel-tested JS/TS function should be covered:\n{text}\n{dossier:#}"
        );
        assert!(
            dossier["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str() == Some("npx vitest run src/tax.test.ts")),
            "{dossier:#}"
        );
    }

    #[test]
    fn review_wires_dart_graph_and_flutter_dart_command_synthesis() {
        let (_dir, root) = init_git_repo(&[
            ("pubspec.yaml", "name: calc_app\nversion: 0.1.0\n"),
            (
                "lib/calc.dart",
                "int computeTax(int cents) {\n  return cents * 10 ~/ 100;\n}\n",
            ),
            (
                "lib/orphan.dart",
                "int unusedHelper(int x) {\n  return x + 1;\n}\n",
            ),
            (
                "test/calc_test.dart",
                concat!(
                    "import 'package:calc_app/calc.dart';\n",
                    "void main() {\n",
                    "  computeTax(100);\n",
                    "}\n",
                ),
            ),
        ]);

        fs::write(
            root.join("lib/calc.dart"),
            "int computeTax(int cents) {\n  return cents * 12 ~/ 100;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("lib/orphan.dart"),
            "int unusedHelper(int x) {\n  return x + 2;\n}\n",
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        let untested: Vec<&str> = dossier["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert!(
            !untested.contains(&"computeTax"),
            "DartGraph should mark computeTax tested:\n{text}\n{dossier:#}"
        );
        assert!(
            untested.contains(&"unusedHelper"),
            "untested Dart file should stay in untested_symbols:\n{text}\n{dossier:#}"
        );
        assert!(
            dossier["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str() == Some("dart test test/calc_test.dart")),
            "{dossier:#}"
        );

        // Switching pubspec.yaml to Flutter SDK synthesizes `flutter test`.
        fs::write(
            root.join("pubspec.yaml"),
            "name: calc_app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        let (flutter_dossier, _) = review_json_and_text(&root, 2);
        assert!(
            flutter_dossier["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str() == Some("flutter test test/calc_test.dart")),
            "{flutter_dossier:#}"
        );
    }

    #[test]
    fn review_wires_type_graph_across_polyglot_ecosystems_and_commands() {
        // 1. C# / Dotnet
        {
            let (_dir, root) = init_git_repo(&[
                (
                    "App.sln",
                    concat!(
                        "Microsoft Visual Studio Solution File, Format Version 12.00\n",
                        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\n",
                        "EndProject\n",
                        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App.Tests\", \"App.Tests\\App.Tests.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\n",
                        "EndProject\n",
                    ),
                ),
                (
                    "App/App.csproj",
                    "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>\n",
                ),
                (
                    "App.Tests/App.Tests.csproj",
                    "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Microsoft.NET.Test.Sdk\" Version=\"17.0.0\" /></ItemGroup></Project>\n",
                ),
                (
                    "App/Calculator.cs",
                    "namespace App;\npublic class Calculator {\n    public int Add(int a, int b) {\n        return a + b;\n    }\n}\n",
                ),
                (
                    "App/Orphan.cs",
                    "namespace App;\npublic class Orphan {\n    public int Unused(int x) {\n        return x + 1;\n    }\n}\n",
                ),
                (
                    "App.Tests/CalculatorTests.cs",
                    concat!(
                        "using App;\n",
                        "namespace App.Tests;\n",
                        "public class CalculatorTests {\n",
                        "    [Fact]\n",
                        "    public void AddsNumbers() {\n",
                        "        var c = new Calculator();\n",
                        "        c.Add(1, 2);\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
            ]);
            fs::write(
                root.join("App/Calculator.cs"),
                "namespace App;\npublic class Calculator {\n    public int Add(int a, int b) {\n        return a + b + 0;\n    }\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("App/Orphan.cs"),
                "namespace App;\npublic class Orphan {\n    public int Unused(int x) {\n        return x + 2;\n    }\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(
                !untested.iter().any(|n| n.ends_with("Add")),
                "C# Calculator.Add should be covered by TypeGraph:\n{text}\n{dossier:#}"
            );
            assert!(
                untested.iter().any(|n| n.ends_with("Unused")),
                "C# Orphan.Unused should stay untested:\n{text}\n{dossier:#}"
            );
            assert!(
                dossier["commands"].as_array().unwrap().iter().any(|c| {
                    c.as_str()
                        == Some(
                            "dotnet test --filter 'FullyQualifiedName~App.Tests.CalculatorTests'",
                        )
                }),
                "{dossier:#}"
            );
        }

        // 2. Java / Maven
        {
            let (_dir, root) = init_git_repo(&[
                (
                    "pom.xml",
                    "<project><artifactId>demo</artifactId></project>\n",
                ),
                (
                    "src/main/java/com/acme/Calc.java",
                    "package com.acme;\npublic class Calc {\n    public int add(int a, int b) {\n        return a + b;\n    }\n}\n",
                ),
                (
                    "src/main/java/com/acme/Orphan.java",
                    "package com.acme;\npublic class Orphan {\n    public int unused(int x) {\n        return x + 1;\n    }\n}\n",
                ),
                (
                    "src/test/java/com/acme/CalcTest.java",
                    "package com.acme;\npublic class CalcTest {\n    @Test\n    public void adds() {\n        new Calc().add(1, 2);\n    }\n}\n",
                ),
            ]);
            fs::write(
                root.join("src/main/java/com/acme/Calc.java"),
                "package com.acme;\npublic class Calc {\n    public int add(int a, int b) {\n        return a + b + 0;\n    }\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/main/java/com/acme/Orphan.java"),
                "package com.acme;\npublic class Orphan {\n    public int unused(int x) {\n        return x + 2;\n    }\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(!untested.iter().any(|n| n.ends_with("add")), "{text}");
            assert!(untested.iter().any(|n| n.ends_with("unused")), "{text}");
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("mvn test -Dtest=com.acme.CalcTest")),
                "{dossier:#}"
            );
        }

        // 3. Kotlin / Gradle
        {
            let (_dir, root) = init_git_repo(&[
                ("build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
                (
                    "src/main/kotlin/com/acme/Calc.kt",
                    "package com.acme\nclass Calc {\n    fun add(a: Int, b: Int): Int {\n        return a + b\n    }\n}\n",
                ),
                (
                    "src/test/kotlin/com/acme/CalcTest.kt",
                    "package com.acme\nclass CalcTest {\n    @Test\n    fun adds() {\n        Calc().add(1, 2)\n    }\n}\n",
                ),
            ]);
            fs::write(
                root.join("src/main/kotlin/com/acme/Calc.kt"),
                "package com.acme\nclass Calc {\n    fun add(a: Int, b: Int): Int {\n        return a + b + 0\n    }\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            assert!(
                dossier["untested_symbols"].as_array().unwrap().is_empty(),
                "{text}\n{dossier:#}"
            );
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("gradle test --tests com.acme.CalcTest")),
                "{dossier:#}"
            );
        }

        // 4. PHP / PHPUnit
        {
            let (_dir, root) = init_git_repo(&[
                (
                    "phpunit.xml",
                    "<phpunit><testsuites><testsuite name=\"unit\"><directory>tests</directory></testsuite></testsuites></phpunit>\n",
                ),
                (
                    "src/Calc.php",
                    "<?php\nnamespace Acme;\nclass Calc {\n    public function add(int $a, int $b): int {\n        return $a + $b;\n    }\n}\n",
                ),
                (
                    "src/Orphan.php",
                    "<?php\nnamespace Acme;\nclass Orphan {\n    public function unused(int $x): int {\n        return $x + 1;\n    }\n}\n",
                ),
                (
                    "tests/CalcTest.php",
                    "<?php\nnamespace Acme;\nclass CalcTest {\n    public function testAdd(): void {\n        (new Calc())->add(1, 2);\n    }\n}\n",
                ),
            ]);
            fs::write(
                root.join("src/Calc.php"),
                "<?php\nnamespace Acme;\nclass Calc {\n    public function add(int $a, int $b): int {\n        return $a + $b + 0;\n    }\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/Orphan.php"),
                "<?php\nnamespace Acme;\nclass Orphan {\n    public function unused(int $x): int {\n        return $x + 2;\n    }\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(!untested.iter().any(|n| n.ends_with("add")), "{text}");
            assert!(untested.iter().any(|n| n.ends_with("unused")), "{text}");
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("phpunit tests/CalcTest.php")),
                "{dossier:#}"
            );
        }

        // 5. Elixir / Mix
        {
            let (_dir, root) = init_git_repo(&[
                ("mix.exs", "defmodule Calc.MixProject do\nend\n"),
                (
                    "lib/calc.ex",
                    "defmodule Acme.Calc do\n  def add(a, b) do\n    a + b\n  end\nend\n",
                ),
                (
                    "lib/orphan.ex",
                    "defmodule Acme.Orphan do\n  def unused(x) do\n    x + 1\n  end\nend\n",
                ),
                (
                    "test/calc_test.exs",
                    "defmodule Acme.CalcTest do\n  use ExUnit.Case\n  test \"adds\" do\n    assert Acme.Calc.add(1, 2) == 3\n  end\nend\n",
                ),
            ]);
            fs::write(
                root.join("lib/calc.ex"),
                "defmodule Acme.Calc do\n  def add(a, b) do\n    a + b + 0\n  end\nend\n",
            )
            .unwrap();
            fs::write(
                root.join("lib/orphan.ex"),
                "defmodule Acme.Orphan do\n  def unused(x) do\n    x + 2\n  end\nend\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(!untested.iter().any(|n| n.ends_with("add")), "{text}");
            assert!(untested.iter().any(|n| n.ends_with("unused")), "{text}");
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("mix test test/calc_test.exs")),
                "{dossier:#}"
            );
        }

        // 6. Swift / SwiftPM
        {
            let (_dir, root) = init_git_repo(&[
                ("Package.swift", "// swift-tools-version:5.9\n"),
                (
                    "Sources/Calc/Calc.swift",
                    "public struct Calc {\n    public func add(_ a: Int, _ b: Int) -> Int {\n        return a + b\n    }\n}\n",
                ),
                (
                    "Sources/Calc/Orphan.swift",
                    "public struct Orphan {\n    public func unused(_ x: Int) -> Int {\n        return x + 1\n    }\n}\n",
                ),
                (
                    "Tests/CalcTests/CalcTests.swift",
                    "import XCTest\n@testable import Calc\nfinal class CalcTests: XCTestCase {\n    func testAdd() {\n        _ = Calc().add(1, 2)\n    }\n}\n",
                ),
            ]);
            fs::write(
                root.join("Sources/Calc/Calc.swift"),
                "public struct Calc {\n    public func add(_ a: Int, _ b: Int) -> Int {\n        return a + b + 0\n    }\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("Sources/Calc/Orphan.swift"),
                "public struct Orphan {\n    public func unused(_ x: Int) -> Int {\n        return x + 2\n    }\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(!untested.iter().any(|n| n.ends_with("add")), "{text}");
            assert!(untested.iter().any(|n| n.ends_with("unused")), "{text}");
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("swift test --filter 'CalcTests\\.CalcTests/'")),
                "{dossier:#}"
            );
        }
    }

    #[test]
    fn review_synthesizes_commands_for_nextest_and_deno() {
        // 1. Cargo Nextest (`.config/nextest.toml`)
        {
            let (_dir, root) = init_git_repo(&[
                (
                    "Cargo.toml",
                    "[package]\nname = \"nx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (".config/nextest.toml", "[profile.default]\nretries = 0\n"),
                (
                    "src/lib.rs",
                    concat!(
                        "pub fn vat(c: i64) -> i64 { c / 5 }\n",
                        "#[cfg(test)]\nmod tests {\n",
                        "    #[test]\n    fn vat_works() { assert_eq!(super::vat(10), 2); }\n",
                        "}\n",
                    ),
                ),
            ]);
            fs::write(
                root.join("src/lib.rs"),
                concat!(
                    "pub fn vat(c: i64) -> i64 { c / 4 }\n",
                    "#[cfg(test)]\nmod tests {\n",
                    "    #[test]\n    fn vat_works() { assert_eq!(super::vat(12), 3); }\n",
                    "}\n",
                ),
            )
            .unwrap();
            let (dossier, _) = review_json_and_text(&root, 2);
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("cargo nextest run tests::vat_works")),
                "{dossier:#}"
            );
        }

        // 2. Deno (`deno.json`, `*_test.ts` + untested sibling)
        {
            let (_dir, root) = init_git_repo(&[
                ("deno.json", "{}\n"),
                (
                    "src/calc.ts",
                    "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
                ),
                (
                    "src/orphan.ts",
                    "export function orphan(x: number): number {\n  return x + 1;\n}\n",
                ),
                (
                    "src/calc_test.ts",
                    "import * as calc from './calc.ts';\nDeno.test('adds', () => { calc.add(1, 2); });\n",
                ),
            ]);
            fs::write(
                root.join("src/calc.ts"),
                "export function add(a: number, b: number): number {\n  return a + b + 0;\n}\n",
            )
            .unwrap();
            fs::write(
                root.join("src/orphan.ts"),
                "export function orphan(x: number): number {\n  return x + 2;\n}\n",
            )
            .unwrap();
            let (dossier, text) = review_json_and_text(&root, 2);
            let untested: Vec<&str> = dossier["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert!(!untested.contains(&"add"), "{text}");
            assert!(untested.contains(&"orphan"), "{text}");
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("deno test src/calc_test.ts")),
                "{dossier:#}"
            );
        }

        // 3. Bun (`bunfig.toml`), Playwright (`playwright.config.ts`), Node `--test`
        for (marker_file, marker_body, test_file, expected_cmd) in [
            (
                "bunfig.toml",
                "[test]\n",
                "src/calc.test.ts",
                "bun test src/calc.test.ts",
            ),
            (
                "playwright.config.ts",
                "export default {};\n",
                "src/calc.spec.ts",
                "npx playwright test src/calc.spec.ts",
            ),
            (
                "package.json",
                r#"{"scripts":{"test":"node --test"}}"#,
                "src/calc.test.js",
                "node --test src/calc.test.js",
            ),
        ] {
            let src_file = if test_file.ends_with(".js") {
                "src/calc.js"
            } else {
                "src/calc.ts"
            };
            let (_dir, root) = init_git_repo(&[
                (marker_file, marker_body),
                (src_file, "export function add(a, b) { return a + b; }\n"),
                (test_file, "import { add } from './calc';\nadd(1, 2);\n"),
            ]);
            fs::write(
                root.join(src_file),
                "export function add(a, b) { return a + b + 0; }\n",
            )
            .unwrap();
            let (dossier, _) = review_json_and_text(&root, 2);
            assert!(
                dossier["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some(expected_cmd)),
                "expected {expected_cmd:?} for {marker_file}: {dossier:#}"
            );
        }
    }

    #[test]
    fn review_calibrates_hubs_bridges_and_risk_against_inferred_edges() {
        let mut files: Vec<(String, String)> = vec![
            (
                "Cargo.toml".into(),
                "[package]\nname = \"noisy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".into(),
            ),
            (
                "src/lib.rs".into(),
                "pub mod model;\npub mod area1;\npub mod area2;\npub mod area3;\npub mod area4;\n"
                    .into(),
            ),
            (
                "src/model/mod.rs".into(),
                concat!(
                    "pub struct MyStatus(pub i32);\n",
                    "impl MyStatus {\n",
                    "    pub fn code(&self) -> i32 {\n",
                    "        self.0\n",
                    "    }\n",
                    "}\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_my_status_code() {\n",
                    "        assert_eq!(MyStatus(200).code(), 200);\n",
                    "    }\n",
                    "}\n",
                )
                .into(),
            ),
        ];

        // 12 files across 4 areas calling `.code()` on an unresolved receiver
        // (resolves to `MyStatus::code` only as `inferred: true` name matches!).
        for area in 1..=4 {
            let mut mod_rs = String::new();
            for idx in 1..=3 {
                mod_rs.push_str(&format!("pub mod f{idx};\n"));
                files.push((
                    format!("src/area{area}/f{idx}.rs"),
                    format!(
                        "pub fn check_{area}_{idx}() -> i32 {{\n    let x = external_call();\n    x.code()\n}}\n"
                    ),
                ));
            }
            files.push((format!("src/area{area}/mod.rs"), mod_rs));
        }

        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let (_dir, root) = init_git_repo(&refs);

        // Modify tested `MyStatus::code` (0 certain callers, 12 possible inferred callers across 4 areas).
        fs::write(
            root.join("src/model/mod.rs"),
            concat!(
                "pub struct MyStatus(pub i32);\n",
                "impl MyStatus {\n",
                "    pub fn code(&self) -> i32 {\n",
                "        self.0.max(0)\n",
                "    }\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn test_my_status_code() {\n",
                "        assert_eq!(MyStatus(200).code(), 200);\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        let summary = &dossier["blast_radius_summary"];
        assert!(
            summary["possible"].as_u64().unwrap() >= 10,
            "expected >=10 inferred blast items to test calibration:\n{text}\n{dossier:#}"
        );
        assert_eq!(summary["certain"], 0, "{summary:#}");
        assert_eq!(summary["hubs_touched"], 0, "{summary:#}");
        assert_eq!(summary["bridges_touched"], 0, "{summary:#}");
        assert_eq!(
            dossier["risk"], "low",
            "inferred-only blast items must NOT trigger RiskTier::High:\n{text}\n{dossier:#}"
        );
        let code_sym = dossier["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"].as_str().is_some_and(|n| n.ends_with("code")))
            .unwrap();
        assert_eq!(code_sym["hub"], false, "{code_sym:#}");
        assert_eq!(code_sym["bridge"], false, "{code_sym:#}");
        assert_eq!(code_sym["in_degree"], 1, "{code_sym:#}");
        assert_eq!(code_sym["caller_files"], 0, "{code_sym:#}");
        assert_eq!(code_sym["caller_areas"], 0, "{code_sym:#}");
        assert!(
            code_sym["possible_in_degree"].as_u64().unwrap() >= 10,
            "{code_sym:#}"
        );
        assert_eq!(code_sym["possible_caller_areas"], 4, "{code_sym:#}");
        // Possible links remain visible in `blast_radius` and labeled `possible: true`.
        let blast = dossier["blast_radius"].as_array().unwrap();
        assert!(!blast.is_empty(), "{dossier:#}");
        assert!(blast.iter().all(|b| b["possible"] == true), "{blast:#?}");
        assert!(text.contains("possible call"), "{text}");

        // Even when untested, 12 inferred-only callers must stay Medium (never High),
        // with 0 certain `in_degree`, `hub == false`, and `bridge == false`.
        fs::write(
            root.join("src/model/mod.rs"),
            concat!(
                "pub struct MyStatus(pub i32);\n",
                "impl MyStatus {\n",
                "    pub fn code(&self) -> i32 {\n",
                "        self.0.max(1)\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        let (untested_dossier, untested_text) = review_json_and_text(&root, 2);
        assert_eq!(
            untested_dossier["risk"], "medium",
            "untested non-hub with only inferred callers should be medium, not high:\n{untested_text}\n{untested_dossier:#}"
        );
        let untested_code = untested_dossier["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"].as_str().is_some_and(|n| n.ends_with("code")))
            .unwrap();
        assert_eq!(untested_code["in_degree"], 0, "{untested_code:#}");
        assert_eq!(untested_code["hub"], false, "{untested_code:#}");
        assert_eq!(untested_code["bridge"], false, "{untested_code:#}");
    }

    #[test]
    fn review_cargo_workspace_uses_package_flag_exact_and_keeps_full_commands() {
        let long_test_name = "this_is_a_very_long_rust_test_function_name_that_exceeds_eighty_bytes_for_display_clipping";
        let (_dir, root) = init_git_repo(&[
            (
                "Cargo.toml",
                concat!(
                    "[workspace]\n",
                    "members = [\".\", \"crates/*\"]\n",
                    "exclude = [\"excluded/*\"]\n\n",
                    "[package]\n",
                    "name = \"ws_root\"\n",
                    "version = \"0.1.0\"\n",
                    "edition = \"2021\"\n",
                ),
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn root_calc(x: i32) -> i32 { x + 1 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn root_calc_works() { assert_eq!(super::root_calc(1), 2); }\n",
                    "}\n",
                ),
            ),
            ("tests/suite/main.rs", "mod cases;\n"),
            (
                "tests/suite/cases.rs",
                "#[test]\nfn suite_checks_root_calc() { assert_eq!(ws_root::root_calc(2), 3); }\n",
            ),
            (
                "crates/member_a/Cargo.toml",
                "[package]\nname = \"member_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/member_a/src/lib.rs",
                &format!(
                    concat!(
                        "pub fn member_helper(x: i32) -> i32 {{ x * 2 }}\n",
                        "#[cfg(test)]\n",
                        "mod tests {{\n",
                        "    #[test]\n",
                        "    fn {name}() {{\n",
                        "        assert_eq!(super::member_helper(3), 6);\n",
                        "    }}\n",
                        "}}\n",
                    ),
                    name = long_test_name,
                ),
            ),
            (
                "crates/member_b/Cargo.toml",
                "[package]\nname = \"member_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/member_b/src/lib.rs",
                concat!(
                    "pub fn param_helper(x: i32) -> i32 { x + 5 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[rstest]\n",
                    "    #[case(1)]\n",
                    "    fn param_cases(#[case] v: i32) {\n",
                    "        assert!(super::param_helper(v) > 0);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "excluded/standalone/Cargo.toml",
                "[package]\nname = \"standalone\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "excluded/standalone/src/lib.rs",
                concat!(
                    "pub fn standalone_fn(x: i32) -> i32 { x + 10 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn standalone_works() { assert_eq!(super::standalone_fn(1), 11); }\n",
                    "}\n",
                ),
            ),
        ]);

        // Modify all four packages so review synthesizes commands for every case.
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub fn root_calc(x: i32) -> i32 { x + 2 }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test]\n",
                "    fn root_calc_works() { assert_eq!(super::root_calc(1), 3); }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("crates/member_a/src/lib.rs"),
            format!(
                concat!(
                    "pub fn member_helper(x: i32) -> i32 {{ x * 3 }}\n",
                    "#[cfg(test)]\n",
                    "mod tests {{\n",
                    "    #[test]\n",
                    "    fn {name}() {{\n",
                    "        assert_eq!(super::member_helper(3), 9);\n",
                    "    }}\n",
                    "}}\n",
                ),
                name = long_test_name,
            ),
        )
        .unwrap();
        fs::write(
            root.join("crates/member_b/src/lib.rs"),
            concat!(
                "pub fn param_helper(x: i32) -> i32 { x + 6 }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[rstest]\n",
                "    #[case(1)]\n",
                "    fn param_cases(#[case] v: i32) {\n",
                "        assert!(super::param_helper(v) > 0);\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("excluded/standalone/src/lib.rs"),
            concat!(
                "pub fn standalone_fn(x: i32) -> i32 { x + 11 }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test]\n",
                "    fn standalone_works() { assert_eq!(super::standalone_fn(1), 12); }\n",
                "}\n",
            ),
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        let commands: Vec<&str> = dossier["commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();

        // 1. Workspace member uses `-p member_a` + `--exact` and NEVER truncates the long test name!
        let expected_member_a =
            format!("cargo test -p member_a -- tests::{long_test_name} --exact");
        assert!(
            commands.contains(&expected_member_a.as_str()),
            "expected workspace -p + --exact full command:\n{commands:#?}\n{text}"
        );
        assert!(
            !commands
                .iter()
                .any(|c| c.contains("--manifest-path crates/member_a/Cargo.toml")),
            "workspace member must not use --manifest-path: {commands:#?}"
        );

        // 2. Root workspace package uses `-p ws_root` + `--exact`, and directory integration
        //    test uses `--test suite`.
        assert!(
            commands.contains(&"cargo test -p ws_root -- tests::root_calc_works --exact"),
            "{commands:#?}"
        );
        assert!(
            commands.contains(
                &"cargo test -p ws_root --test suite -- cases::suite_checks_root_calc --exact"
            ),
            "{commands:#?}"
        );

        // 3. Parameterized `#[rstest]` omits `--exact` while still using `-p member_b`.
        assert!(
            commands.contains(&"cargo test -p member_b tests::param_cases"),
            "parameterized rstest should omit --exact: {commands:#?}"
        );

        // 4. Excluded standalone crate falls back to `--manifest-path`.
        assert!(
            commands.contains(
                &"cargo test --manifest-path excluded/standalone/Cargo.toml -- tests::standalone_works --exact"
            ),
            "excluded crate should fall back to --manifest-path: {commands:#?}"
        );

        // 5. Display line in `Tests` cleanly truncates >80-byte test name with `…`,
        //    while `Run` line keeps the full untruncated filter.
        let test_display_line = text
            .lines()
            .find(|line| line.contains("crates/member_a/src/lib.rs:") && line.contains("[test]"))
            .unwrap_or_else(|| panic!("missing member_a test line:\n{text}"));
        assert!(
            test_display_line.contains("… [test]"),
            "truncated display name should end with ellipsis: {test_display_line}"
        );
        assert!(
            text.contains(&expected_member_a),
            "Run section must contain full untruncated command:\n{text}"
        );
    }

    #[test]
    fn review_deep_test_walk_reaches_helpers_beyond_four_hops() {
        let (_dir, root) = init_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"deepwalk\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "fn deep_helper(x: i32) -> i32 { x + 1 }\n",
                    "fn layer_1(x: i32) -> i32 { deep_helper(x) }\n",
                    "fn layer_2(x: i32) -> i32 { layer_1(x) }\n",
                    "fn layer_3(x: i32) -> i32 { layer_2(x) }\n",
                    "fn layer_4(x: i32) -> i32 { layer_3(x) }\n",
                    "fn layer_5(x: i32) -> i32 { layer_4(x) }\n",
                    "pub fn layer_6(x: i32) -> i32 { layer_5(x) }\n",
                    "pub fn orphan_helper(x: i32) -> i32 { x * 2 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn test_top_layer() {\n",
                    "        assert!(super::layer_6(1) > 0);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ]);

        // Modify BOTH `deep_helper` (7 hops below `test_top_layer`) and `orphan_helper` (0 tests).
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "fn deep_helper(x: i32) -> i32 { x + 2 }\n",
                "fn layer_1(x: i32) -> i32 { deep_helper(x) }\n",
                "fn layer_2(x: i32) -> i32 { layer_1(x) }\n",
                "fn layer_3(x: i32) -> i32 { layer_2(x) }\n",
                "fn layer_4(x: i32) -> i32 { layer_3(x) }\n",
                "fn layer_5(x: i32) -> i32 { layer_4(x) }\n",
                "pub fn layer_6(x: i32) -> i32 { layer_5(x) }\n",
                "pub fn orphan_helper(x: i32) -> i32 { x * 3 }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test]\n",
                "    fn test_top_layer() {\n",
                "        assert!(super::layer_6(1) > 0);\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        let (dossier, text) = review_json_and_text(&root, 2);
        let untested: Vec<&str> = dossier["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert!(
            !untested.iter().any(|n| n.ends_with("deep_helper")),
            "7-hop helper should be reached by deeper TEST_WALK:\n{text}\n{dossier:#}"
        );
        assert!(
            untested.iter().any(|n| n.ends_with("orphan_helper")),
            "genuinely untested helper must remain in untested_symbols:\n{text}\n{dossier:#}"
        );
        let tests = dossier["tests"].as_array().unwrap();
        assert!(
            tests
                .iter()
                .any(|t| t["name"] == "tests::test_top_layer" && t["hops"] == 7),
            "expected test_top_layer at 7 hops: {tests:#?}"
        );
    }

    #[test]
    fn review_traces_idl_and_sql_schema_blast_radius_without_false_coverage_gaps() {
        let (_dir, root) = init_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"schemarev\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "pub mod proto_orders;\n"),
            (
                "src/proto_orders.rs",
                concat!(
                    "pub fn build_order(req: CreateOrderRequest) -> i64 {\n",
                    "    let _ = req;\n",
                    "    100\n",
                    "}\n\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_build_order() {\n",
                    "        let _ = build_order;\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "proto/common.proto",
                concat!(
                    "syntax = \"proto3\";\n",
                    "package shop.v1;\n\n",
                    "message Money {\n",
                    "  int64 units = 1;\n",
                    "}\n",
                ),
            ),
            (
                "proto/orders.proto",
                concat!(
                    "syntax = \"proto3\";\n",
                    "package shop.v1;\n\n",
                    "import \"common.proto\";\n\n",
                    "message CreateOrderRequest {\n",
                    "  string customer_id = 1;\n",
                    "  Money total = 2;\n",
                    "}\n\n",
                    "message ProtoOrder {\n",
                    "  string id = 1;\n",
                    "}\n\n",
                    "message UnusedProtoNote {\n",
                    "  string note = 1;\n",
                    "}\n\n",
                    "service OrderService {\n",
                    "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                    "}\n",
                ),
            ),
            (
                "schema/api.graphql",
                concat!(
                    "type GraphqlOrder {\n",
                    "  id: ID!\n",
                    "  total: Int!\n",
                    "}\n\n",
                    "input CreateGraphqlOrderInput {\n",
                    "  total: Int!\n",
                    "}\n\n",
                    "type Mutation {\n",
                    "  createGraphqlOrder(input: CreateGraphqlOrderInput!): GraphqlOrder!\n",
                    "}\n",
                ),
            ),
            (
                "prisma/schema.prisma",
                concat!(
                    "datasource db {\n",
                    "  provider = \"postgresql\"\n",
                    "}\n\n",
                    "model PrismaOrder {\n",
                    "  id Int @id\n",
                    "  total Int\n",
                    "}\n\n",
                    "enum PrismaOrderStatus {\n",
                    "  OPEN\n",
                    "  CLOSED\n",
                    "}\n",
                ),
            ),
            (
                "db/schema.sql",
                concat!(
                    "CREATE TABLE purchase_orders (\n",
                    "  id INTEGER PRIMARY KEY,\n",
                    "  total INTEGER NOT NULL\n",
                    ");\n\n",
                    "CREATE FUNCTION compute_sql_fee(amount INTEGER) RETURNS INTEGER AS $$\n",
                    "BEGIN\n",
                    "  RETURN amount / 10;\n",
                    "END;\n",
                    "$$ LANGUAGE plpgsql;\n",
                ),
            ),
            ("package.json", r#"{"devDependencies":{"vitest":"^1.0.0"}}"#),
            (
                "src/orders.ts",
                concat!(
                    "import type { PrismaOrder } from '@prisma/client';\n\n",
                    "export function renderPrismaOrder(order: PrismaOrder): number {\n",
                    "  return order.total;\n",
                    "}\n\n",
                    "export function formatGraphqlOrder(order: GraphqlOrder): number {\n",
                    "  return order.total;\n",
                    "}\n",
                ),
            ),
            (
                "src/orders.test.ts",
                concat!(
                    "import { renderPrismaOrder, formatGraphqlOrder } from './orders';\n\n",
                    "test('renders schema orders', () => {\n",
                    "  expect(renderPrismaOrder({ id: 1, total: 10 })).toBe(10);\n",
                    "  expect(formatGraphqlOrder({ id: '1', total: 20 })).toBe(20);\n",
                    "});\n",
                ),
            ),
            (
                "backend/orders.py",
                concat!(
                    "def list_purchase_orders():\n",
                    "    return db.execute('SELECT id, total FROM purchase_orders')\n",
                ),
            ),
        ]);

        // 1. Committed branch edit modifying Protobuf `CreateOrderRequest` + `UnusedProtoNote`.
        git(&root, &["checkout", "-b", "feat/proto-currency"]);
        fs::write(
            root.join("proto/orders.proto"),
            concat!(
                "syntax = \"proto3\";\n",
                "package shop.v1;\n\n",
                "import \"common.proto\";\n\n",
                "message CreateOrderRequest {\n",
                "  string customer_id = 1;\n",
                "  Money total = 2;\n",
                "  string currency = 3;\n",
                "}\n\n",
                "message ProtoOrder {\n",
                "  string id = 1;\n",
                "}\n\n",
                "message UnusedProtoNote {\n",
                "  string note = 1;\n",
                "  string author = 2;\n",
                "}\n\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                "}\n",
            ),
        )
        .unwrap();
        git(&root, &["commit", "-am", "add currency field to proto"]);

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let since_main = Since::resolve(&ws, false, Some("main")).unwrap();
        let proto_text = render_review(&ws, &index, &since_main, 2, 8192, false).unwrap();
        let proto_json: Value =
            serde_json::from_str(&render_review(&ws, &index, &since_main, 2, 8192, true).unwrap())
                .unwrap();

        assert_eq!(proto_json["files"]["source"], 1, "{proto_json:#}");
        assert_eq!(proto_json["files"]["other"], 0, "{proto_json:#}");
        assert_eq!(
            proto_json["diff_summary"][0]["category"], "source",
            "{proto_json:#}"
        );
        assert_eq!(proto_json["risk"], "medium", "{proto_text}\n{proto_json:#}");
        assert!(
            proto_json["untested_symbols"]
                .as_array()
                .unwrap()
                .is_empty(),
            "declarative proto messages must never trigger Coverage gaps:\n{proto_text}\n{proto_json:#}"
        );
        assert!(!proto_text.contains("Coverage gaps"), "{proto_text}");

        let proto_req = proto_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "CreateOrderRequest")
            .unwrap_or_else(|| panic!("missing CreateOrderRequest:\n{proto_text}\n{proto_json:#}"));
        assert_eq!(proto_req["kind"], "message");
        assert_eq!(proto_req["bridge"], true, "{proto_req:#}");
        assert_eq!(proto_req["cross_language_bridge"], true, "{proto_req:#}");
        assert_eq!(proto_req["bridge_detail"], "Protobuf↔Rust", "{proto_req:#}");

        let proto_blast = proto_json["blast_radius"].as_array().unwrap();
        assert!(
            proto_blast.iter().any(|b| b["hop"] == 1
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("build_order"))),
            "cross-language Rust caller must appear in blast_radius:\n{proto_text}\n{proto_blast:#?}"
        );
        let proto_tests = proto_json["tests"].as_array().unwrap();
        assert!(
            proto_tests.iter().any(|t| t["name"]
                .as_str()
                .is_some_and(|n| n.ends_with("test_build_order"))),
            "downstream Rust test must surface in Tests:\n{proto_text}\n{proto_tests:#?}"
        );
        assert!(
            proto_json["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().is_some_and(|s| s.contains("cargo test"))),
            "Run section must synthesize cargo test command:\n{proto_text}\n{proto_json:#}"
        );

        // 2. GraphQL + Prisma + SQL (including SQL CREATE FUNCTION) edit on main.
        git(&root, &["checkout", "main"]);
        fs::write(
            root.join("schema/api.graphql"),
            concat!(
                "type GraphqlOrder {\n",
                "  id: ID!\n",
                "  total: Int!\n",
                "  currency: String!\n",
                "}\n\n",
                "input CreateGraphqlOrderInput {\n",
                "  total: Int!\n",
                "}\n\n",
                "type Mutation {\n",
                "  createGraphqlOrder(input: CreateGraphqlOrderInput!): GraphqlOrder!\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("prisma/schema.prisma"),
            concat!(
                "datasource db {\n",
                "  provider = \"postgresql\"\n",
                "}\n\n",
                "model PrismaOrder {\n",
                "  id Int @id\n",
                "  total Int\n",
                "  currency String\n",
                "}\n\n",
                "enum PrismaOrderStatus {\n",
                "  OPEN\n",
                "  CLOSED\n",
                "  REFUNDED\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("db/schema.sql"),
            concat!(
                "CREATE TABLE purchase_orders (\n",
                "  id INTEGER PRIMARY KEY,\n",
                "  total INTEGER NOT NULL,\n",
                "  currency TEXT NOT NULL\n",
                ");\n\n",
                "CREATE FUNCTION compute_sql_fee(amount INTEGER) RETURNS INTEGER AS $$\n",
                "BEGIN\n",
                "  RETURN amount / 8;\n",
                "END;\n",
                "$$ LANGUAGE plpgsql;\n",
            ),
        )
        .unwrap();

        let (schema_json, schema_text) = review_json_and_text(&root, 2);
        assert_eq!(schema_json["files"]["source"], 3, "{schema_json:#}");
        assert_eq!(schema_json["files"]["other"], 0, "{schema_json:#}");
        assert_eq!(
            schema_json["risk"], "medium",
            "{schema_text}\n{schema_json:#}"
        );
        assert!(
            schema_json["untested_symbols"]
                .as_array()
                .unwrap()
                .is_empty(),
            "GraphQL/Prisma/SQL schema definitions (including SQL functions) must not emit Coverage gaps:\n{schema_text}\n{schema_json:#}"
        );
        assert!(!schema_text.contains("Coverage gaps"), "{schema_text}");

        let changed = schema_json["changed_symbols"].as_array().unwrap();
        for (sym, expected_bridge) in [
            ("GraphqlOrder", "GraphQL↔TypeScript"),
            ("PrismaOrder", "Prisma↔TypeScript"),
            ("purchase_orders", "SQL↔Python"),
        ] {
            let entry = changed
                .iter()
                .find(|s| s["name"] == sym)
                .unwrap_or_else(|| panic!("missing {sym}:\n{schema_text}\n{changed:#?}"));
            assert_eq!(entry["bridge"], true, "{entry:#}");
            assert_eq!(entry["bridge_detail"], expected_bridge, "{entry:#}");
        }
        let blast = schema_json["blast_radius"].as_array().unwrap();
        for caller in [
            "formatGraphqlOrder",
            "renderPrismaOrder",
            "list_purchase_orders",
        ] {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == caller),
                "expected cross-language caller {caller} in blast_radius:\n{schema_text}\n{blast:#?}"
            );
        }
        assert!(
            schema_json["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str() == Some("npx vitest run src/orders.test.ts")),
            "expected vitest command from Prisma/GraphQL -> TS -> test reachability:\n{schema_text}\n{schema_json:#}"
        );

        // 3. Deleting a referenced Protobuf message reports the deletion and external caller,
        //    while editing an isolated schema type stays low risk with honest `isolated` reason.
        git(&root, &["checkout", "--", "."]);
        fs::write(
            root.join("proto/orders.proto"),
            concat!(
                "syntax = \"proto3\";\n",
                "package shop.v1;\n\n",
                "import \"common.proto\";\n\n",
                "message ProtoOrder {\n",
                "  string id = 1;\n",
                "}\n\n",
                "message UnusedProtoNote {\n",
                "  string note = 1;\n",
                "}\n",
            ),
        )
        .unwrap();
        let (del_json, del_text) = review_json_and_text(&root, 2);
        let del_sym = del_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "CreateOrderRequest" && s["status"] == "deleted")
            .unwrap_or_else(|| {
                panic!("deleted proto message should be reported:\n{del_text}\n{del_json:#}")
            });
        assert!(
            del_sym["external_refs"].as_u64().unwrap() >= 1,
            "deleted proto message must report external Rust caller:\n{del_text}\n{del_sym:#}"
        );
        assert!(
            del_json["blast_radius"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| {
                    b["dependent"]["name"]
                        .as_str()
                        .is_some_and(|n| n.ends_with("build_order"))
                }),
            "blast radius must surface caller of deleted proto message:\n{del_text}\n{del_json:#}"
        );
        assert_ne!(
            del_json["risk"], "low",
            "deleting a referenced proto message must elevate risk:\n{del_text}\n{del_json:#}"
        );

        git(&root, &["checkout", "--", "."]);
        fs::write(
            root.join("proto/orders.proto"),
            concat!(
                "syntax = \"proto3\";\n",
                "package shop.v1;\n\n",
                "import \"common.proto\";\n\n",
                "message CreateOrderRequest {\n",
                "  string customer_id = 1;\n",
                "  Money total = 2;\n",
                "}\n\n",
                "message ProtoOrder {\n",
                "  string id = 1;\n",
                "}\n\n",
                "message UnusedProtoNote {\n",
                "  string note = 1;\n",
                "  string detail = 2;\n",
                "}\n\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                "}\n",
            ),
        )
        .unwrap();
        let (iso_json, iso_text) = review_json_and_text(&root, 2);
        assert_eq!(iso_json["risk"], "low", "{iso_text}\n{iso_json:#}");
        assert!(
            iso_json["untested_symbols"].as_array().unwrap().is_empty(),
            "{iso_text}\n{iso_json:#}"
        );
        assert_eq!(
            iso_json["risk_reasons"],
            json!(["isolated"]),
            "isolated untested schema change should say 'isolated', not 'isolated & tested':\n{iso_text}"
        );

        // 4. Multi-hop `.proto` import blast radius (`common.proto::Money` -> `orders.proto::CreateOrderRequest`
        //    -> `src/proto_orders.rs::build_order` -> `test_build_order`), `.gql` classification, and
        //    `changed_symbol_coverage` parity across all four schema languages.
        git(&root, &["checkout", "--", "."]);
        fs::write(
            root.join("proto/common.proto"),
            concat!(
                "syntax = \"proto3\";\n",
                "package shop.v1;\n\n",
                "message Money {\n",
                "  int64 units = 1;\n",
                "  string currency = 2;\n",
                "}\n",
            ),
        )
        .unwrap();
        let (money_json, money_text) = review_json_and_text(&root, 2);
        let money_blast = money_json["blast_radius"].as_array().unwrap();
        assert!(
            money_blast
                .iter()
                .any(|b| b["hop"] == 1 && b["dependent"]["name"] == "CreateOrderRequest"),
            "1-hop imported proto dependent must appear:\n{money_text}\n{money_blast:#?}"
        );
        assert!(
            money_blast.iter().any(|b| b["hop"] == 2
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("build_order"))),
            "2-hop cross-language Rust caller must appear:\n{money_text}\n{money_blast:#?}"
        );
        assert!(
            money_json["tests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("test_build_order"))
                    && t["hops"] == 3),
            "3-hop Rust test must be reached from imported proto message:\n{money_text}\n{money_json:#}"
        );
        assert!(
            money_json["untested_symbols"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{money_text}\n{money_json:#}"
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let idx = Index::open(&ws).unwrap();
        for schema_path in [
            "proto/orders.proto",
            "schema/api.graphql",
            "schema/ops.gql",
            "prisma/schema.prisma",
            "db/schema.sql",
        ] {
            assert_eq!(
                classify_file(&idx, schema_path, 5),
                FileCategory::Source,
                "{schema_path} must classify as Source"
            );
        }
        for sym in [
            "UnusedProtoNote",
            "OrderService::CreateOrder",
            "GraphqlOrder",
            "Mutation::createGraphqlOrder",
            "PrismaOrder",
            "purchase_orders",
            "compute_sql_fee",
        ] {
            let id = idx.select(sym).unwrap();
            let (_, is_gap) = changed_symbol_coverage(&idx, id);
            assert!(
                !is_gap,
                "schema symbol {sym} must not be reported as a coverage gap"
            );
        }
    }

    #[test]
    fn review_traces_openapi_bridge_blast_radius_zero_coverage_gaps_and_deleted_symbols() {
        if !Grammar::Python.is_available() || !Grammar::TypeScript.is_available() {
            return;
        }
        let (_dir, root) = init_git_repo(&[
            (
                "spec/common.yaml",
                concat!(
                    "openapi: 3.0.3\n",
                    "components:\n",
                    "  schemas:\n",
                    "    Money:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        amount:\n",
                    "          type: integer\n",
                ),
            ),
            (
                "spec/openapi.yaml",
                concat!(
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
                    "  /legacy:\n",
                    "    delete:\n",
                    "      operationId: deleteLegacyOrder\n",
                    "      responses:\n",
                    "        '204':\n",
                    "          description: removed\n",
                    "components:\n",
                    "  schemas:\n",
                    "    Order:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        total:\n",
                    "          $ref: './common.yaml#/components/schemas/Money'\n",
                    "    UnusedSpecSchema:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        note:\n",
                    "          type: string\n",
                ),
            ),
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
                "web/orders.ts",
                concat!(
                    "export async function fetchOrder(id: string) {\n",
                    "  return fetch(`/api/v1/orders/${id}`);\n",
                    "}\n",
                ),
            ),
            (
                "web/orders.test.ts",
                concat!(
                    "import { fetchOrder } from './orders';\n",
                    "it('fetches order', () => {\n",
                    "  return fetchOrder('1');\n",
                    "});\n",
                ),
            ),
        ]);

        // 1. Edit `getOrder` + `UnusedSpecSchema` in `spec/openapi.yaml`:
        //    - Classified as Source (even under `spec/`!)
        //    - Surfaces `[bridge:OpenAPI↔Python/TypeScript]`
        //    - Blast radius includes Python handler, TS caller, and reachable tests
        //    - ZERO false coverage gaps on declarative OpenAPI endpoints/schemas!
        fs::write(
            root.join("spec/openapi.yaml"),
            concat!(
                "openapi: 3.0.3\n",
                "servers:\n",
                "  - url: /api/v1\n",
                "paths:\n",
                "  /orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrder\n",
                "      summary: Fetch one order\n",
                "      responses:\n",
                "        '200':\n",
                "          content:\n",
                "            application/json:\n",
                "              schema:\n",
                "                $ref: '#/components/schemas/Order'\n",
                "  /legacy:\n",
                "    delete:\n",
                "      operationId: deleteLegacyOrder\n",
                "      responses:\n",
                "        '204':\n",
                "          description: removed\n",
                "components:\n",
                "  schemas:\n",
                "    Order:\n",
                "      type: object\n",
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
                "    UnusedSpecSchema:\n",
                "      type: object\n",
                "      properties:\n",
                "        note:\n",
                "          type: string\n",
                "        extra:\n",
                "          type: string\n",
            ),
        )
        .unwrap();

        let (rev_json, rev_text) = review_json_and_text(&root, 2);
        assert_eq!(rev_json["files"]["source"], json!(1), "{rev_text}");
        assert!(
            rev_text.contains("[bridge:OpenAPI↔Python/TypeScript]"),
            "expected [bridge:OpenAPI↔Python/TypeScript] in review output:\n{rev_text}"
        );
        assert!(
            rev_json["untested_symbols"].as_array().unwrap().is_empty(),
            "declarative OpenAPI endpoint/schema must emit ZERO coverage gaps:\n{rev_text}\n{rev_json:#}"
        );
        assert!(
            !rev_text.contains("Coverage gap"),
            "review text must not contain Coverage gap:\n{rev_text}"
        );
        let blast = rev_json["blast_radius"].as_array().unwrap();
        assert!(
            blast
                .iter()
                .any(|b| b["dependent"]["name"] == "get_order_handler"),
            "blast radius missed Python handler:\n{rev_text}\n{blast:#?}"
        );
        assert!(
            blast.iter().any(|b| b["dependent"]["name"] == "fetchOrder"),
            "blast radius missed TS caller:\n{rev_text}\n{blast:#?}"
        );
        let tests_arr = rev_json["tests"].as_array().unwrap();
        assert!(
            tests_arr
                .iter()
                .any(|t| t["name"] == "test_get_order_handler"),
            "review tests missed Python test:\n{rev_text}\n{tests_arr:#?}"
        );

        // 2. Delete `deleteLegacyOrder` endpoint and `UnusedSpecSchema` schema from `spec/openapi.yaml`.
        fs::write(
            root.join("spec/openapi.yaml"),
            concat!(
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
            ),
        )
        .unwrap();

        let (del_json, del_text) = review_json_and_text(&root, 2);
        let deleted = del_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c.get("status").and_then(Value::as_str) == Some("deleted"))
            .filter_map(|c| Some((c.get("name")?.as_str()?, c.get("kind")?.as_str()?)))
            .collect::<Vec<_>>();
        assert!(
            deleted.contains(&("deleteLegacyOrder", "endpoint")),
            "deleted OpenAPI endpoint must be detected:\n{del_text}\n{del_json:#}"
        );
        assert!(
            deleted.contains(&("UnusedSpecSchema", "schema")),
            "deleted OpenAPI schema must be detected:\n{del_text}\n{del_json:#}"
        );
    }

    #[test]
    fn review_traces_rust_trait_blast_radius_callers_impls_tests_and_deletions() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Tester"]);
        git(root, &["config", "user.email", "tester@example.com"]);

        write_files(
            root,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"traitrev\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub mod scanner;\npub mod worker;\npub mod other;\npub mod runner;\npub mod direct;\n",
                ),
                (
                    "src/scanner.rs",
                    concat!(
                        "pub trait Scanner {\n",
                        "    fn scan(&self) -> u32;\n",
                        "    fn verify(&self) -> bool;\n",
                        "}\n",
                    ),
                ),
                (
                    "src/worker.rs",
                    concat!(
                        "use crate::scanner::Scanner;\n",
                        "pub struct Worker;\n",
                        "impl Scanner for Worker {\n",
                        "    fn scan(&self) -> u32 {\n",
                        "        42\n",
                        "    }\n",
                        "    fn verify(&self) -> bool {\n",
                        "        true\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/other.rs",
                    concat!(
                        "use crate::scanner::Scanner;\n",
                        "pub struct OtherWorker;\n",
                        "impl Scanner for OtherWorker {\n",
                        "    fn scan(&self) -> u32 {\n",
                        "        7\n",
                        "    }\n",
                        "    fn verify(&self) -> bool {\n",
                        "        false\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/runner.rs",
                    concat!(
                        "use crate::scanner::Scanner;\n",
                        "pub fn via_dyn(s: &dyn Scanner) -> u32 {\n",
                        "    if s.verify() { s.scan() } else { 0 }\n",
                        "}\n",
                        "pub fn via_generic<T: Scanner>(s: &T) -> u32 {\n",
                        "    s.scan()\n",
                        "}\n",
                        "#[cfg(test)]\n",
                        "mod tests {\n",
                        "    use super::*;\n",
                        "    use crate::worker::Worker;\n",
                        "    #[test]\n",
                        "    fn test_dyn_scan() {\n",
                        "        assert_eq!(via_dyn(&Worker), 42);\n",
                        "    }\n",
                        "    #[test]\n",
                        "    fn test_generic_scan() {\n",
                        "        assert_eq!(via_generic(&Worker), 42);\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/direct.rs",
                    concat!(
                        "use crate::scanner::Scanner;\n",
                        "use crate::worker::Worker;\n",
                        "pub fn direct_worker(w: &Worker) -> u32 {\n",
                        "    w.scan()\n",
                        "}\n",
                        "#[cfg(test)]\n",
                        "mod tests {\n",
                        "    use super::*;\n",
                        "    #[test]\n",
                        "    fn test_direct_worker() {\n",
                        "        assert_eq!(direct_worker(&Worker), 42);\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
            ],
        );
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial"]);

        // Clean checkout JSON still exposes uniform deterministic `blast_radius_summary`.
        let (clean_json, _) = review_json_and_text(root, 2);
        assert_eq!(clean_json["risk"], "low");
        assert_eq!(clean_json["blast_radius_summary"]["total"], 0);
        assert_eq!(clean_json["blast_radius_summary"]["hubs_touched"], 0);

        // 1. Edit `Scanner::scan` trait method -> must trace BOTH `&dyn`/`<T: Trait>` callers
        //    AND concrete `impl Scanner for Worker`/`OtherWorker` AND direct caller + all 3 tests!
        fs::write(
            root.join("src/scanner.rs"),
            concat!(
                "pub trait Scanner {\n",
                "    /// Updated scan contract.\n",
                "    fn scan(&self) -> u32;\n",
                "    fn verify(&self) -> bool;\n",
                "}\n",
            ),
        )
        .unwrap();
        let (trait_json, trait_text) = review_json_and_text(root, 2);
        let (trait_json2, trait_text2) = review_json_and_text(root, 2);
        assert_eq!(trait_text, trait_text2, "review text must be deterministic");
        assert_eq!(trait_json, trait_json2, "review JSON must be deterministic");
        assert!(
            trait_json["untested_symbols"]
                .as_array()
                .unwrap()
                .is_empty(),
            "tested trait method must not report false coverage gap:\n{trait_text}\n{trait_json:#}"
        );
        let blast = trait_json["blast_radius"].as_array().unwrap();
        for expected in [
            "via_dyn",
            "via_generic",
            "Worker::scan",
            "OtherWorker::scan",
        ] {
            assert!(
                blast.iter().any(|b| b["hop"] == 1
                    && b["dependent"]["name"]
                        .as_str()
                        .is_some_and(|n| n.ends_with(expected))),
                "1-hop blast radius missed {expected}:\n{trait_text}\n{blast:#?}"
            );
        }
        assert!(
            blast.iter().any(|b| b["relationship"] == "dispatch"
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("Worker::scan"))),
            "trait-dispatch edge should be labeled dispatch:\n{trait_text}\n{blast:#?}"
        );
        assert!(
            blast.iter().any(|b| b["hop"] == 2
                && b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("direct_worker"))),
            "2-hop blast radius missed direct_worker via Worker::scan:\n{trait_text}\n{blast:#?}"
        );
        let tests_arr = trait_json["tests"].as_array().unwrap();
        for expected_test in ["test_dyn_scan", "test_generic_scan", "test_direct_worker"] {
            assert!(
                tests_arr.iter().any(|t| t["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(expected_test))),
                "review tests missed {expected_test}:\n{trait_text}\n{tests_arr:#?}"
            );
        }
        assert!(
            trait_json["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("cargo test")),
            "review commands missed cargo test:\n{trait_json:#}"
        );

        // 2. Edit ONLY `Worker::scan` -> traces `direct_worker`, `Scanner::scan`, `via_dyn`,
        //    `via_generic` without falsely hitting sibling `OtherWorker::scan`!
        git(root, &["checkout", "--", "src/scanner.rs"]);
        fs::write(
            root.join("src/worker.rs"),
            concat!(
                "use crate::scanner::Scanner;\n",
                "pub struct Worker;\n",
                "impl Scanner for Worker {\n",
                "    fn scan(&self) -> u32 {\n",
                "        43\n",
                "    }\n",
                "    fn verify(&self) -> bool {\n",
                "        true\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        let (impl_json, impl_text) = review_json_and_text(root, 2);
        let impl_blast = impl_json["blast_radius"].as_array().unwrap();
        for expected in ["direct_worker", "Scanner::scan", "via_dyn", "via_generic"] {
            assert!(
                impl_blast.iter().any(|b| b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(expected))),
                "Worker::scan blast radius missed {expected}:\n{impl_text}\n{impl_blast:#?}"
            );
        }
        assert!(
            !impl_blast.iter().any(|b| b["dependent"]["name"]
                .as_str()
                .is_some_and(|n| n.ends_with("OtherWorker::scan"))),
            "Worker::scan edit must NOT bleed into sibling OtherWorker::scan:\n{impl_text}\n{impl_blast:#?}"
        );
        assert!(
            impl_json["untested_symbols"].as_array().unwrap().is_empty(),
            "Worker::scan must have 0 coverage gaps:\n{impl_text}"
        );

        // 3. Delete `Scanner::verify` from trait -> reports deleted symbol with BOTH
        //    caller `via_dyn` AND orphaned concrete impls `Worker::verify` / `OtherWorker::verify`!
        git(root, &["checkout", "--", "src/worker.rs"]);
        fs::write(
            root.join("src/scanner.rs"),
            "pub trait Scanner {\n    fn scan(&self) -> u32;\n}\n",
        )
        .unwrap();
        let (del_json, del_text) = review_json_and_text(root, 2);
        let del_blast = del_json["blast_radius"].as_array().unwrap();
        assert!(
            del_json["changed_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| {
                    c["status"] == "deleted"
                        && c["name"].as_str().is_some_and(|n| n.ends_with("verify"))
                        && c["external_refs"].as_u64().unwrap_or(0) >= 3
                }),
            "deleted trait method must report external refs across callers & impls:\n{del_text}\n{del_json:#}"
        );
        for expected in ["via_dyn", "Worker::verify", "OtherWorker::verify"] {
            assert!(
                del_blast.iter().any(|b| b["dependent"]["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(expected))),
                "deleted Scanner::verify blast radius missed {expected}:\n{del_text}\n{del_blast:#?}"
            );
        }
    }

    #[test]
    fn review_external_trait_impl_has_zero_false_coverage_gaps_while_flagging_untested_inherent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "user.name", "Tester"]);
        git(root, &["config", "user.email", "tester@example.com"]);

        write_files(
            root,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"extrev\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    "pub mod report;\npub mod visitor;\npub mod api;\n",
                ),
                (
                    "src/report.rs",
                    concat!(
                        "use std::fmt;\n",
                        "pub struct Report {\n",
                        "    pub count: usize,\n",
                        "}\n",
                        "impl Report {\n",
                        "    pub fn new(count: usize) -> Self {\n",
                        "        Self { count }\n",
                        "    }\n",
                        "    fn format_detail(&self) -> usize {\n",
                        "        self.count * 2\n",
                        "    }\n",
                        "    pub fn dead_helper(&self) -> usize {\n",
                        "        999\n",
                        "    }\n",
                        "}\n",
                        "impl fmt::Display for Report {\n",
                        "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n",
                        "        write!(f, \"{}\", self.format_detail())\n",
                        "    }\n",
                        "}\n",
                        "pub struct NeverTested {\n",
                        "    pub code: u32,\n",
                        "}\n",
                        "impl fmt::Display for NeverTested {\n",
                        "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n",
                        "        write!(f, \"{}\", self.code)\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/visitor.rs",
                    concat!(
                        "pub struct Collector {\n",
                        "    pub seen: usize,\n",
                        "}\n",
                        "impl Collector {\n",
                        "    fn bump(&mut self) {\n",
                        "        self.seen += 1;\n",
                        "    }\n",
                        "}\n",
                        "impl external_ast::Visit for Collector {\n",
                        "    fn visit_item(&mut self) {\n",
                        "        self.bump();\n",
                        "    }\n",
                        "}\n",
                        "pub fn run_collector() -> usize {\n",
                        "    let mut c = Collector { seen: 0 };\n",
                        "    external_ast::walk(&mut c);\n",
                        "    c.seen\n",
                        "}\n",
                    ),
                ),
                (
                    "src/api.rs",
                    concat!(
                        "use crate::report::Report;\n",
                        "use crate::visitor::run_collector;\n",
                        "pub struct Receipt {\n",
                        "    pub total: Report,\n",
                        "}\n",
                        "pub fn render_report(r: &Report) -> String {\n",
                        "    format!(\"{r}\")\n",
                        "}\n",
                        "#[cfg(test)]\n",
                        "mod tests {\n",
                        "    use super::*;\n",
                        "    #[test]\n",
                        "    fn test_render_report() {\n",
                        "        let r = Report::new(3);\n",
                        "        assert_eq!(render_report(&r), \"6\");\n",
                        "    }\n",
                        "    #[test]\n",
                        "    fn test_receipt_wrapper() {\n",
                        "        let rec = Receipt { total: Report::new(2) };\n",
                        "        assert_eq!(rec.total.count, 2);\n",
                        "    }\n",
                        "    #[test]\n",
                        "    fn test_run_collector() {\n",
                        "        let _ = run_collector();\n",
                        "    }\n",
                        "}\n",
                    ),
                ),
            ],
        );
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial"]);

        // 1. Edit `Report::fmt` (`impl Display for Report`) and `Collector::visit_item`
        //    (`impl external_ast::Visit for Collector`) -> ZERO false coverage gaps,
        //    and external callers + tests are surfaced cleanly!
        let report_src = fs::read_to_string(root.join("src/report.rs")).unwrap();
        fs::write(
            root.join("src/report.rs"),
            report_src.replace(
                "write!(f, \"{}\", self.format_detail())",
                "write!(f, \"count={}\", self.format_detail())",
            ),
        )
        .unwrap();
        let visitor_src = fs::read_to_string(root.join("src/visitor.rs")).unwrap();
        fs::write(
            root.join("src/visitor.rs"),
            visitor_src.replace("self.bump();", "self.bump();\n        self.bump();"),
        )
        .unwrap();

        let (rev_json, rev_text) = review_json_and_text(root, 2);
        assert!(
            rev_json["untested_symbols"].as_array().unwrap().is_empty(),
            "tested external-trait impls must report ZERO coverage gaps:\n{rev_text}\n{rev_json:#}"
        );
        assert!(
            !rev_text.contains("Coverage gaps"),
            "review text must not contain Coverage gaps:\n{rev_text}"
        );
        let blast = rev_json["blast_radius"].as_array().unwrap();
        assert!(
            blast.iter().any(|b| b["dependent"]["name"]
                .as_str()
                .is_some_and(|n| n.ends_with("render_report"))),
            "external-trait impl blast radius missed render_report:\n{rev_text}\n{blast:#?}"
        );
        let tests_arr = rev_json["tests"].as_array().unwrap();
        for expected_test in ["test_render_report", "test_run_collector"] {
            assert!(
                tests_arr.iter().any(|t| t["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(expected_test))),
                "review tests missed {expected_test}:\n{rev_text}\n{tests_arr:#?}"
            );
        }

        // 2. SOUNDNESS: editing untested inherent `Report::dead_helper` and untested
        //    `NeverTested::fmt` MUST still be flagged as genuine coverage gaps!
        git(root, &["checkout", "--", "src/report.rs", "src/visitor.rs"]);
        let report_src = fs::read_to_string(root.join("src/report.rs")).unwrap();
        fs::write(
            root.join("src/report.rs"),
            report_src.replace("999", "1000").replace(
                "write!(f, \"{}\", self.code)",
                "write!(f, \"code={}\", self.code)",
            ),
        )
        .unwrap();
        let (gap_json, gap_text) = review_json_and_text(root, 2);
        let untested: Vec<&str> = gap_json["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert!(
            untested.iter().any(|n| n.ends_with("dead_helper")),
            "inherent untested method on tested Report must stay a coverage gap:\n{gap_text}\n{untested:?}"
        );
        assert!(
            untested.iter().any(|n| n.ends_with("NeverTested::fmt")),
            "external trait impl on untested NeverTested must stay a coverage gap:\n{gap_text}\n{untested:?}"
        );
    }

    #[test]
    fn review_bridges_cpp_and_c_header_impl_blast_radius_and_test_coverage() {
        if !Grammar::Cpp.is_available() || !Grammar::C.is_available() {
            return;
        }
        let (_dir, root) = init_git_repo(&[
            (
                "cpp/order.hpp",
                concat!(
                    "#pragma once\n",
                    "class OrderService {\n",
                    "public:\n",
                    "  void create();\n",
                    "  void validate();\n",
                    "  void untested_op();\n",
                    "};\n",
                ),
            ),
            (
                "cpp/order.cpp",
                concat!(
                    "#include \"order.hpp\"\n\n",
                    "void OrderService::validate() {}\n",
                    "void OrderService::create() {\n",
                    "  this->validate();\n",
                    "}\n",
                    "void OrderService::untested_op() {}\n",
                ),
            ),
            (
                "cpp/main.cpp",
                concat!(
                    "#include <memory>\n",
                    "#include \"order.hpp\"\n\n",
                    "void dispatch_cpp_order() {\n",
                    "  std::unique_ptr<OrderService> svc = std::make_unique<OrderService>();\n",
                    "  svc->create();\n",
                    "}\n",
                ),
            ),
            (
                "tests/order_test.cpp",
                concat!(
                    "#include \"../cpp/order.hpp\"\n",
                    "void dispatch_cpp_order();\n",
                    "void test_order_service() {\n",
                    "  OrderService svc;\n",
                    "  svc.create();\n",
                    "}\n",
                ),
            ),
            (
                "c/api.h",
                "int compute_tax(int cents);\nint total_with_tax(int cents);\n",
            ),
            (
                "c/api.c",
                concat!(
                    "#include \"api.h\"\n",
                    "int compute_tax(int cents) { return cents / 10; }\n",
                    "int total_with_tax(int cents) { return cents + compute_tax(cents); }\n",
                ),
            ),
            (
                "tests/api_test.c",
                concat!(
                    "#include \"../c/api.h\"\n",
                    "int test_total_with_tax(void) { return total_with_tax(100); }\n",
                ),
            ),
        ]);

        // 1. Edit `cpp/order.cpp::OrderService::create`: bridges through `cpp/order.hpp`
        //    to `dispatch_cpp_order` and `tests/order_test.cpp`, with ZERO false coverage gaps.
        fs::write(
            root.join("cpp/order.cpp"),
            concat!(
                "#include \"order.hpp\"\n\n",
                "void OrderService::validate() {}\n",
                "void OrderService::create() {\n",
                "  this->validate();\n",
                "  this->validate();\n",
                "}\n",
                "void OrderService::untested_op() {}\n",
            ),
        )
        .unwrap();
        let (cpp_json, cpp_text) = review_json_and_text(&root, 2);
        assert!(
            cpp_json["untested_symbols"].as_array().unwrap().is_empty(),
            "tested C++ out-of-line impl must emit ZERO coverage gaps:\n{cpp_text}\n{cpp_json:#}"
        );
        let blast = cpp_json["blast_radius"].as_array().unwrap();
        assert!(
            blast
                .iter()
                .any(|b| b["dependent"]["name"] == "OrderService::create"
                    && b["dependent"]["file"] == "cpp/order.hpp"),
            "blast radius missed bridged header decl:\n{cpp_text}\n{blast:#?}"
        );
        assert!(
            blast
                .iter()
                .any(|b| b["dependent"]["name"] == "dispatch_cpp_order"),
            "blast radius missed cpp/main.cpp caller via header:\n{cpp_text}\n{blast:#?}"
        );
        let tests_arr = cpp_json["tests"].as_array().unwrap();
        assert!(
            tests_arr
                .iter()
                .any(|t| t["file"] == "tests/order_test.cpp"),
            "review tests missed tests/order_test.cpp:\n{cpp_text}\n{tests_arr:#?}"
        );

        // 2. Edit `c/api.h::compute_tax` when ONLY the `.c` impl is called & tested via `total_with_tax`:
        //    bridging `.h -> .c` must surface `c/api.c::compute_tax` and `tests/api_test.c` with 0 coverage gaps.
        git(&root, &["checkout", "--", "cpp/order.cpp"]);
        fs::write(
            root.join("c/api.h"),
            "int compute_tax(int cents); /* updated */\nint total_with_tax(int cents);\n",
        )
        .unwrap();
        let (c_json, c_text) = review_json_and_text(&root, 2);
        assert!(
            c_json["untested_symbols"].as_array().unwrap().is_empty(),
            "header prototype whose .c impl is tested must emit ZERO coverage gaps:\n{c_text}\n{c_json:#}"
        );
        let c_blast = c_json["blast_radius"].as_array().unwrap();
        assert!(
            c_blast
                .iter()
                .any(|b| b["dependent"]["name"] == "compute_tax"
                    && b["dependent"]["file"] == "c/api.c"),
            "blast radius missed bridged c/api.c impl:\n{c_text}\n{c_blast:#?}"
        );
        assert!(
            c_json["tests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["file"] == "tests/api_test.c"),
            "review tests missed tests/api_test.c via c/api.c impl:\n{c_text}\n{c_json:#}"
        );

        // 3. Soundness: editing genuinely untested `OrderService::untested_op` still flags a coverage gap.
        git(&root, &["checkout", "--", "c/api.h"]);
        fs::write(
            root.join("cpp/order.cpp"),
            concat!(
                "#include \"order.hpp\"\n\n",
                "void OrderService::validate() {}\n",
                "void OrderService::create() {\n",
                "  this->validate();\n",
                "}\n",
                "void OrderService::untested_op() { int x = 1; (void)x; }\n",
            ),
        )
        .unwrap();
        let (gap_json, gap_text) = review_json_and_text(&root, 2);
        let untested: Vec<&str> = gap_json["untested_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert!(
            untested.contains(&"OrderService::untested_op"),
            "genuinely untested C++ method must still be reported as a coverage gap:\n{gap_text}\n{untested:?}"
        );
    }

    #[test]
    fn review_traces_asyncapi_2_and_3_bridges_zero_coverage_gaps_and_deleted_channels() {
        if !Grammar::Python.is_available() || !Grammar::TypeScript.is_available() {
            return;
        }
        let (_dir, root) = init_git_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"evrev\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "spec/orders_asyncapi.yaml",
                concat!(
                    "asyncapi: 2.6.0\n",
                    "channels:\n",
                    "  orders.created:\n",
                    "    publish:\n",
                    "      operationId: publishOrderCreated\n",
                    "      message:\n",
                    "        $ref: '#/components/messages/OrderCreated'\n",
                    "    subscribe:\n",
                    "      operationId: onOrderCreated\n",
                    "      message:\n",
                    "        $ref: '#/components/messages/OrderCreated'\n",
                    "  orders.legacy:\n",
                    "    subscribe:\n",
                    "      operationId: onLegacyOrder\n",
                    "      message:\n",
                    "        $ref: '#/components/messages/LegacyOrder'\n",
                    "components:\n",
                    "  messages:\n",
                    "    OrderCreated:\n",
                    "      payload:\n",
                    "        $ref: '#/components/schemas/OrderPayload'\n",
                    "    LegacyOrder:\n",
                    "      payload:\n",
                    "        $ref: '#/components/schemas/UnusedAsyncSchema'\n",
                    "  schemas:\n",
                    "    OrderPayload:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        id:\n",
                    "          type: string\n",
                    "    UnusedAsyncSchema:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        note:\n",
                    "          type: string\n",
                ),
            ),
            (
                "events/users_asyncapi.json",
                concat!(
                    "{\n",
                    "  \"asyncapi\": \"3.0.0\",\n",
                    "  \"channels\": {\n",
                    "    \"userSignedup\": {\n",
                    "      \"address\": \"user/signedup\",\n",
                    "      \"messages\": {\n",
                    "        \"signedUp\": { \"$ref\": \"#/components/messages/UserSignedUp\" }\n",
                    "      }\n",
                    "    }\n",
                    "  },\n",
                    "  \"operations\": {\n",
                    "    \"sendUserSignedup\": {\n",
                    "      \"action\": \"send\",\n",
                    "      \"channel\": { \"$ref\": \"#/channels/userSignedup\" },\n",
                    "      \"messages\": [\n",
                    "        { \"$ref\": \"#/channels/userSignedup/messages/signedUp\" }\n",
                    "      ]\n",
                    "    }\n",
                    "  },\n",
                    "  \"components\": {\n",
                    "    \"messages\": {\n",
                    "      \"UserSignedUp\": {\n",
                    "        \"payload\": { \"$ref\": \"#/components/schemas/UserSignedUpPayload\" }\n",
                    "      }\n",
                    "    },\n",
                    "    \"schemas\": {\n",
                    "      \"UserSignedUpPayload\": {\n",
                    "        \"type\": \"object\",\n",
                    "        \"properties\": { \"userId\": { \"type\": \"string\" } }\n",
                    "      }\n",
                    "    }\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub const ORDERS_CREATED: &str = \"orders.created\";\n",
                    "pub struct OrderPayload { pub id: String }\n",
                    "pub fn publish_order_created(payload: OrderPayload) -> (&'static str, String) {\n",
                    "    (ORDERS_CREATED, payload.id)\n",
                    "}\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_publish_order_created() {\n",
                    "        let (ch, _) = publish_order_created(OrderPayload { id: \"1\".into() });\n",
                    "        assert_eq!(ch, ORDERS_CREATED);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "worker/consumer.py",
                concat!(
                    "def on_order_created(event):\n",
                    "    return event\n\n",
                    "def on_legacy_order(event):\n",
                    "    return event\n",
                ),
            ),
            (
                "worker/test_consumer.py",
                concat!(
                    "from worker.consumer import on_order_created, on_legacy_order\n\n",
                    "def test_on_order_created():\n",
                    "    assert on_order_created({})\n\n",
                    "def test_on_legacy_order():\n",
                    "    assert on_legacy_order({})\n",
                ),
            ),
            (
                "web/events.ts",
                concat!(
                    "export function sendUserSignedup(userId: string) {\n",
                    "  return { userId };\n",
                    "}\n",
                ),
            ),
            (
                "web/events.test.ts",
                concat!(
                    "import { sendUserSignedup } from './events';\n",
                    "it('sends signup event', () => {\n",
                    "  return sendUserSignedup('42');\n",
                    "});\n",
                ),
            ),
        ]);

        // 1. Edit AsyncAPI 2.x (`spec/orders_asyncapi.yaml`, under `spec/`!) and
        //    AsyncAPI 3.x (`events/users_asyncapi.json`):
        //    - Both classified as Source (`files.source == 2`)
        //    - ZERO false Coverage gaps on declarative AsyncAPI definitions
        //    - Surfaces `[bridge:AsyncAPI↔Rust]`, `[bridge:AsyncAPI↔Python]`, `[bridge:AsyncAPI↔TypeScript]`
        //    - Blast radius & tests reach Rust, Python, and TypeScript producers/consumers!
        fs::write(
            root.join("spec/orders_asyncapi.yaml"),
            concat!(
                "asyncapi: 2.6.0\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      operationId: publishOrderCreated\n",
                "      summary: Emit order created event\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "    subscribe:\n",
                "      operationId: onOrderCreated\n",
                "      summary: Consume order created event\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "  orders.legacy:\n",
                "    subscribe:\n",
                "      operationId: onLegacyOrder\n",
                "      message:\n",
                "        $ref: '#/components/messages/LegacyOrder'\n",
                "components:\n",
                "  messages:\n",
                "    OrderCreated:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/OrderPayload'\n",
                "    LegacyOrder:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/UnusedAsyncSchema'\n",
                "  schemas:\n",
                "    OrderPayload:\n",
                "      type: object\n",
                "      properties:\n",
                "        id:\n",
                "          type: string\n",
                "        currency:\n",
                "          type: string\n",
                "    UnusedAsyncSchema:\n",
                "      type: object\n",
                "      properties:\n",
                "        note:\n",
                "          type: string\n",
                "        extra:\n",
                "          type: string\n",
            ),
        )
        .unwrap();
        let users_src = fs::read_to_string(root.join("events/users_asyncapi.json")).unwrap();
        fs::write(
            root.join("events/users_asyncapi.json"),
            users_src.replace(
                "\"action\": \"send\",",
                "\"action\": \"send\",\n      \"summary\": \"Send signup\",",
            ),
        )
        .unwrap();

        let (rev_json, rev_text) = review_json_and_text(&root, 2);
        assert_eq!(rev_json["files"]["source"], json!(2), "{rev_text}");
        assert!(
            rev_json["untested_symbols"].as_array().unwrap().is_empty(),
            "declarative AsyncAPI specs must emit ZERO coverage gaps:\n{rev_text}\n{rev_json:#}"
        );
        assert!(
            !rev_text.contains("Coverage gap"),
            "review text must not contain Coverage gap:\n{rev_text}"
        );
        for badge in [
            "[bridge:AsyncAPI↔Rust]",
            "[bridge:AsyncAPI↔Python]",
            "[bridge:AsyncAPI↔TypeScript]",
        ] {
            assert!(
                rev_text.contains(badge),
                "expected {badge} in review output:\n{rev_text}"
            );
        }
        let blast = rev_json["blast_radius"].as_array().unwrap();
        for expected in [
            "publish_order_created",
            "on_order_created",
            "sendUserSignedup",
        ] {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == expected),
                "AsyncAPI blast radius missed {expected}:\n{rev_text}\n{blast:#?}"
            );
        }
        let tests_arr = rev_json["tests"].as_array().unwrap();
        for expected_test in [
            "test_publish_order_created",
            "test_on_order_created",
            "\"sends signup event\"",
        ] {
            assert!(
                tests_arr.iter().any(|t| t["name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(expected_test))),
                "AsyncAPI review tests missed {expected_test}:\n{rev_text}\n{tests_arr:#?}"
            );
        }

        // 2. Delete `orders.legacy` channel, `LegacyOrder` message, and `UnusedAsyncSchema` schema
        //    from `spec/orders_asyncapi.yaml` -> detects all 3 deletions and surfaces external Python caller!
        git(&root, &["checkout", "--", "events/users_asyncapi.json"]);
        fs::write(
            root.join("spec/orders_asyncapi.yaml"),
            concat!(
                "asyncapi: 2.6.0\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      operationId: publishOrderCreated\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "    subscribe:\n",
                "      operationId: onOrderCreated\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "components:\n",
                "  messages:\n",
                "    OrderCreated:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/OrderPayload'\n",
                "  schemas:\n",
                "    OrderPayload:\n",
                "      type: object\n",
                "      properties:\n",
                "        id:\n",
                "          type: string\n",
            ),
        )
        .unwrap();

        let (del_json, del_text) = review_json_and_text(&root, 2);
        let deleted: Vec<(&str, &str)> = del_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c.get("status").and_then(Value::as_str) == Some("deleted"))
            .filter_map(|c| Some((c.get("name")?.as_str()?, c.get("kind")?.as_str()?)))
            .collect();
        for expected in [
            ("orders.legacy", "channel"),
            ("LegacyOrder", "message"),
            ("UnusedAsyncSchema", "schema"),
        ] {
            assert!(
                deleted.contains(&expected),
                "deleted AsyncAPI symbol {expected:?} must be detected:\n{del_text}\n{del_json:#}"
            );
        }
        let legacy_del = del_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "orders.legacy" && c["status"] == "deleted")
            .unwrap();
        assert!(
            legacy_del["external_refs"].as_u64().unwrap_or(0) >= 1,
            "deleted orders.legacy channel must report Python external caller:\n{del_text}\n{legacy_del:#}"
        );
        assert_ne!(
            del_json["risk"], "low",
            "deleting a referenced AsyncAPI channel must elevate risk:\n{del_text}\n{del_json:#}"
        );
        assert!(
            del_json["blast_radius"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["dependent"]["name"] == "on_legacy_order"),
            "blast radius must surface Python consumer of deleted AsyncAPI channel:\n{del_text}\n{del_json:#}"
        );
    }

    #[test]
    fn review_nextjs_sveltekit_http_and_openapi_bridges_zero_coverage_gaps() {
        if !Grammar::TypeScript.is_available() {
            return;
        }
        let (_dir, root) = init_git_repo(&[
            (
                "package.json",
                "{\"name\":\"web\",\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
            ),
            (
                "spec/openapi.yaml",
                concat!(
                    "openapi: 3.0.3\n",
                    "paths:\n",
                    "  /api/items/{id}:\n",
                    "    post:\n",
                    "      operationId: updateItem\n",
                    "      responses:\n",
                    "        '200':\n",
                    "          description: ok\n",
                ),
            ),
            (
                "src/app/api/orders/[id]/route.ts",
                concat!(
                    "export async function GET(req: Request) {\n",
                    "  return Response.json({ ok: true });\n",
                    "}\n",
                    "export async function DELETE(req: Request) {\n",
                    "  return Response.json({ deleted: true });\n",
                    "}\n",
                ),
            ),
            (
                "src/routes/api/items/[id]/+server.ts",
                concat!(
                    "export async function POST() {\n",
                    "  return Response.json({ saved: true });\n",
                    "}\n",
                ),
            ),
            (
                "src/web/orders.ts",
                concat!(
                    "export function fetchOrder() {\n",
                    "  return fetch('/api/orders/42');\n",
                    "}\n",
                    "export function removeOrder() {\n",
                    "  return fetch('/api/orders/42', { method: 'DELETE' });\n",
                    "}\n",
                    "export function saveItem() {\n",
                    "  return ky.post('/api/items/7', { json: {} });\n",
                    "}\n",
                ),
            ),
            (
                "src/web/orders.test.ts",
                concat!(
                    "import { fetchOrder, saveItem } from './orders';\n",
                    "it('fetches order and saves item', () => {\n",
                    "  fetchOrder();\n",
                    "  saveItem();\n",
                    "});\n",
                ),
            ),
        ]);

        // 1. Edit same-language Next.js route handler `GET` (no OpenAPI spec for `/api/orders`):
        //    surfaces `[bridge:HTTP]`, frontend caller in blast radius, Vitest test, and ZERO coverage gaps.
        fs::write(
            root.join("src/app/api/orders/[id]/route.ts"),
            concat!(
                "export async function GET(req: Request) {\n",
                "  return Response.json({ ok: true, v: 2 });\n",
                "}\n",
                "export async function DELETE(req: Request) {\n",
                "  return Response.json({ deleted: true });\n",
                "}\n",
            ),
        )
        .unwrap();
        let (next_json, next_text) = review_json_and_text(&root, 2);
        assert!(
            next_text.contains("[bridge:HTTP]"),
            "Next.js same-language HTTP route must emit [bridge:HTTP]:\n{next_text}"
        );
        assert!(
            next_json["untested_symbols"].as_array().unwrap().is_empty(),
            "covered Next.js GET handler must emit zero coverage gaps:\n{next_text}\n{next_json:#}"
        );
        assert!(
            next_json["blast_radius"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["dependent"]["name"] == "fetchOrder"),
            "Next.js blast radius missed frontend caller:\n{next_text}"
        );

        // 2. Edit OpenAPI `/api/items/{id}` bound to SvelteKit `+server.ts::POST`:
        //    surfaces `[bridge:OpenAPI↔TypeScript]`, SvelteKit handler + client, and ZERO coverage gaps.
        git(
            &root,
            &["checkout", "--", "src/app/api/orders/[id]/route.ts"],
        );
        fs::write(
            root.join("spec/openapi.yaml"),
            concat!(
                "openapi: 3.0.3\n",
                "paths:\n",
                "  /api/items/{id}:\n",
                "    post:\n",
                "      operationId: updateItem\n",
                "      summary: Update item\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        )
        .unwrap();
        let (oa_json, oa_text) = review_json_and_text(&root, 2);
        assert!(
            oa_text.contains("[bridge:OpenAPI↔TypeScript]"),
            "OpenAPI -> SvelteKit must emit [bridge:OpenAPI↔TypeScript]:\n{oa_text}"
        );
        assert!(
            oa_json["untested_symbols"].as_array().unwrap().is_empty(),
            "OpenAPI edit must emit zero coverage gaps:\n{oa_text}"
        );
        let oa_blast = oa_json["blast_radius"].as_array().unwrap();
        assert!(
            oa_blast.iter().any(|b| b["dependent"]["name"] == "POST"
                && b["dependent"]["file"] == "src/routes/api/items/[id]/+server.ts"),
            "OpenAPI blast radius missed SvelteKit POST handler:\n{oa_text}\n{oa_blast:#?}"
        );

        // 3. Delete Next.js `DELETE` route handler: surfaces external caller `removeOrder`.
        git(&root, &["checkout", "--", "spec/openapi.yaml"]);
        fs::write(
            root.join("src/app/api/orders/[id]/route.ts"),
            "export async function GET(req: Request) {\n  return Response.json({ ok: true });\n}\n",
        )
        .unwrap();
        let (del_json, del_text) = review_json_and_text(&root, 2);
        assert!(
            del_json["blast_radius"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["dependent"]["name"] == "removeOrder"),
            "deleting Next.js DELETE handler must surface removeOrder caller:\n{del_text}\n{del_json:#}"
        );
    }

    #[test]
    fn review_sql_table_edit_traces_all_orm_languages_prisma_and_cpp_templates() {
        if !Grammar::Sql.is_available() || !Grammar::TypeScript.is_available() {
            return;
        }
        let mut files: Vec<(&str, &str)> = vec![
            (
                "package.json",
                "{\"name\":\"orm\",\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
            ),
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (\n  id INT PRIMARY KEY,\n  total INT\n);\n",
            ),
            (
                "prisma/schema.prisma",
                "model PurchaseOrder {\n  id Int @id\n}\n",
            ),
            (
                "src/db/schema.ts",
                "export const purchaseOrders = pgTable(\"purchase_orders\", { id: serial(\"id\") });\n",
            ),
            (
                "src/repo/orders.ts",
                concat!(
                    "export function listOrders(db: any) {\n",
                    "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                    "}\n",
                    "@Entity(\"purchase_orders\")\n",
                    "export class OrderEntity {\n",
                    "  static findActive() { return []; }\n",
                    "}\n",
                    "export function activeTotals() {\n",
                    "  return OrderEntity.findActive();\n",
                    "}\n",
                ),
            ),
            (
                "src/repo/orders.test.ts",
                concat!(
                    "import { activeTotals } from './orders';\n",
                    "it('loads active orders', () => {\n",
                    "  activeTotals();\n",
                    "});\n",
                ),
            ),
        ];
        if Grammar::Python.is_available() {
            files.push((
                "py/models.py",
                concat!(
                    "class SaOrder(Base):\n",
                    "    __tablename__ = \"purchase_orders\"\n",
                    "    @classmethod\n",
                    "    def recent(cls): return []\n",
                ),
            ));
            files.push((
                "py/test_models.py",
                "from py.models import SaOrder\ndef test_recent():\n    SaOrder.recent()\n",
            ));
        }
        if Grammar::Java.is_available() {
            files.push((
                "java/OrderJpa.java",
                "@Table(name = \"purchase_orders\")\npublic class OrderJpa {}\n",
            ));
        }
        if Grammar::Ruby.is_available() {
            files.push((
                "rb/order.rb",
                "class OrderRecord < ApplicationRecord\n  self.table_name = \"purchase_orders\"\nend\n",
            ));
        }
        if Grammar::Php.is_available() {
            files.push((
                "php/Order.php",
                "<?php\nclass OrderModel extends Model {\n  protected $table = 'purchase_orders';\n}\n",
            ));
        }
        if Grammar::Cpp.is_available() {
            files.push((
                "cpp/repo.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace a::b {\n",
                    "template <typename T>\n",
                    "class Repo {\n",
                    "public:\n",
                    "  void save(const T& item);\n",
                    "};\n",
                    "}\n",
                ),
            ));
            files.push((
                "cpp/repo.cpp",
                concat!(
                    "#include \"repo.hpp\"\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::save(const T& item) {\n",
                    "  int x = 1;\n",
                    "}\n",
                ),
            ));
            files.push((
                "tests/repo_test.cpp",
                concat!(
                    "#include \"../cpp/repo.hpp\"\n",
                    "struct Order {};\n",
                    "void test_repo_save() {\n",
                    "  a::b::Repo<Order> repo;\n",
                    "  Order o;\n",
                    "  repo.save(o);\n",
                    "}\n",
                ),
            ));
        }

        let (_dir, root) = init_git_repo(&files);

        // 1. Edit `db/schema.sql::purchase_orders`: verify `[bridge:SQL↔...]` provenance,
        //    all downstream ORM models/repos/owned-method callers, Prisma, and tests!
        fs::write(
            root.join("db/schema.sql"),
            "CREATE TABLE purchase_orders (\n  id INT PRIMARY KEY,\n  total INT,\n  currency TEXT\n);\n",
        )
        .unwrap();
        let (sql_json, sql_text) = review_json_and_text(&root, 3);
        assert!(
            sql_text.contains("[bridge:SQL↔")
                && sql_text.contains("Prisma")
                && sql_text.contains("TypeScript"),
            "expected [bridge:SQL↔...] provenance in review:\n{sql_text}"
        );
        assert!(
            sql_json["untested_symbols"].as_array().unwrap().is_empty(),
            "SQL DDL edit must emit zero coverage gaps:\n{sql_text}"
        );
        let blast = sql_json["blast_radius"].as_array().unwrap();
        for expected in ["PurchaseOrder", "listOrders", "OrderEntity", "activeTotals"] {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == expected),
                "SQL blast radius missed {expected}:\n{sql_text}\n{blast:#?}"
            );
        }
        if Grammar::Python.is_available() {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == "SaOrder"),
                "SQL blast radius missed Python SaOrder:\n{sql_text}"
            );
            assert!(
                sql_json["commands"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c.as_str() == Some("pytest py/test_models.py::test_recent")),
                "SQL edit missed pytest command:\n{sql_text}"
            );
        }
        if Grammar::Java.is_available() {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == "OrderJpa"),
                "SQL blast radius missed Java JPA OrderJpa:\n{sql_text}"
            );
        }
        if Grammar::Ruby.is_available() {
            assert!(
                blast
                    .iter()
                    .any(|b| b["dependent"]["name"] == "OrderRecord"),
                "SQL blast radius missed Ruby ActiveRecord OrderRecord:\n{sql_text}"
            );
        }
        if Grammar::Php.is_available() {
            assert!(
                blast.iter().any(|b| b["dependent"]["name"] == "OrderModel"),
                "SQL blast radius missed PHP Eloquent OrderModel:\n{sql_text}"
            );
        }

        // 2. Edit C++ templated nested-namespace `.cpp` impl: bridges through `.hpp` to test with zero gaps!
        if Grammar::Cpp.is_available() {
            git(&root, &["checkout", "--", "db/schema.sql"]);
            fs::write(
                root.join("cpp/repo.cpp"),
                concat!(
                    "#include \"repo.hpp\"\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::save(const T& item) {\n",
                    "  int x = 2;\n",
                    "}\n",
                ),
            )
            .unwrap();
            let (cpp_json, cpp_text) = review_json_and_text(&root, 3);
            assert!(
                cpp_json["untested_symbols"].as_array().unwrap().is_empty(),
                "covered C++ templated nested-ns impl must emit zero coverage gaps:\n{cpp_text}\n{cpp_json:#}"
            );
            assert!(
                cpp_json["blast_radius"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b["dependent"]["name"] == "Repo::save"
                        && b["dependent"]["file"] == "cpp/repo.hpp"),
                "C++ templated blast radius missed header decl:\n{cpp_text}"
            );
        }
    }
}
