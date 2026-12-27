use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use regex::Regex;

use crate::index::{Definition, Edge, Index, Removed, RustModuleInfo, is_call, nul_paths};
use justless_core::workspace::{Location, Workspace, display_path};
use justless_state::capture;
use justless_state::seen::{Memory, Symbol};
use justless_syntax::rust_syntax::Kind;

static HUNK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("Git hunk pattern")
});

/// Cached file text, O(1) 1-based line lookup, and lazily-computed digests for
/// a single `context` / `pack` invocation so multi-hit files are never read or
/// hashed from disk more than once.
pub struct CachedSource {
    pub text: String,
    line_starts: Vec<usize>,
    digest: Option<String>,
    revision: Option<String>,
}

impl CachedSource {
    fn new(text: String) -> Self {
        let line_starts = build_line_starts(&text);
        Self {
            text,
            line_starts,
            digest: None,
            revision: None,
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// 1-based line slice matching `str::lines()` semantics (strips `\n` and `\r\n`).
    pub fn line(&self, line_no: usize) -> Option<&str> {
        let idx = line_no.checked_sub(1)?;
        let start = *self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.text.len());
        let raw = &self.text[start..end];
        Some(match raw.strip_suffix('\n') {
            Some(stripped) => stripped.strip_suffix('\r').unwrap_or(stripped),
            None => raw,
        })
    }

    pub fn digest(&mut self) -> &str {
        let text = &self.text;
        self.digest
            .get_or_insert_with(|| capture::source_digest(text.as_bytes()))
            .as_str()
    }

    pub fn revision(&mut self, file: &str) -> &str {
        let text = &self.text;
        self.revision
            .get_or_insert_with(|| justless_core::text::revision_for(file, text.as_bytes()))
            .as_str()
    }
}

fn build_line_starts(text: &str) -> Vec<usize> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut starts = Vec::with_capacity(bytes.len() / 40 + 1);
    starts.push(0);
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' && i + 1 < bytes.len() {
            starts.push(i + 1);
        }
    }
    starts
}

#[derive(Default)]
pub struct SourceCache {
    entries: HashMap<String, Option<CachedSource>>,
    reads: usize,
    /// `max_file_bytes`, read from the settings at the first read.
    max_bytes: Option<u64>,
}

impl SourceCache {
    pub fn get_or_read(&mut self, workspace: &Workspace, file: &str) -> Result<&mut CachedSource> {
        if !matches!(self.entries.get(file), Some(Some(_))) {
            let path = workspace.source_path(file)?;
            let cap = self.max_bytes(workspace)?;
            self.reads += 1;
            // Within `max_file_bytes`, as `read` and the index take a file, so a
            // larger file, one that grew since the scan, or a named pipe, is never
            // read whole.
            let text =
                justless_core::text::read_regular_text_capped(&path, cap).map_err(|error| {
                    if justless_core::text::is_over_cap(&error) {
                        anyhow::anyhow!("{file} is over max_file_bytes ({cap} bytes)")
                    } else {
                        anyhow::Error::new(error).context(format!("read {file}"))
                    }
                })?;
            self.entries
                .insert(file.to_owned(), Some(CachedSource::new(text)));
        }
        Ok(self
            .entries
            .get_mut(file)
            .and_then(Option::as_mut)
            .expect("cached source just inserted"))
    }

    pub fn get_or_try_read(
        &mut self,
        workspace: &Workspace,
        file: &str,
    ) -> Option<&mut CachedSource> {
        if !self.entries.contains_key(file) {
            let cap = self.max_bytes(workspace).ok();
            let loaded = workspace
                .source_path(file)
                .ok()
                .zip(cap)
                .and_then(|(path, cap)| {
                    self.reads += 1;
                    justless_core::text::read_regular_text_capped(&path, cap)
                        .ok()
                        .map(CachedSource::new)
                });
            self.entries.insert(file.to_owned(), loaded);
        }
        self.entries.get_mut(file).and_then(Option::as_mut)
    }

    fn max_bytes(&mut self, workspace: &Workspace) -> Result<u64> {
        if let Some(cap) = self.max_bytes {
            return Ok(cap);
        }
        let cap = workspace.settings()?.max_file_bytes;
        self.max_bytes = Some(cap);
        Ok(cap)
    }

    #[cfg(test)]
    pub fn reads(&self) -> usize {
        self.reads
    }
}

pub use justless_core::text::Report;

/// Longest common directory prefix (ending in `/`) shared by all `paths`.
pub fn common_dir_prefix(paths: &[&str]) -> String {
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

/// Returns a hoistable directory prefix (ending in `/`) when `paths` share a
/// deep directory prefix (`>= 3` segments, or `>= 2` segments across at least
/// 3 path occurrences), no path needs control-char quoting, and emitting
/// `{line_prefix}{prefix}\n` saves at least 8 bytes over repeating `prefix`.
pub fn hoistable_dir_prefix(paths: &[&str], line_prefix: &str) -> Option<String> {
    if paths.len() < 2 {
        return None;
    }
    if paths.iter().any(|path| display_path(path) != *path) {
        return None;
    }
    let common = common_dir_prefix(paths);
    let depth = common
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .count();
    if depth < 2 || (depth == 2 && paths.len() < 3) {
        return None;
    }
    let base_line_bytes = line_prefix.len() + common.len() + 1;
    let repeated_bytes = paths.len() * common.len();
    (repeated_bytes >= base_line_bytes + 8).then_some(common)
}

pub fn display_with_base<'a>(file: &'a str, base: Option<&str>) -> std::borrow::Cow<'a, str> {
    if let Some(prefix) = base
        && let Some(rel) = file.strip_prefix(prefix)
    {
        return display_path(rel);
    }
    display_path(file)
}

pub fn format_location_with_base(location: &Location, base: Option<&str>) -> String {
    let file = display_with_base(&location.file, base);
    if location.start == location.end {
        format!("{file}:{}", location.start)
    } else {
        format!("{file}:{}-{}", location.start, location.end)
    }
}

fn describe(definition: &Definition) -> String {
    describe_with_base(definition, None)
}

fn describe_with_base(definition: &Definition, base: Option<&str>) -> String {
    let kind = if definition.test {
        "test"
    } else {
        &definition.kind
    };
    format!(
        "{} [{kind}] at {}",
        definition.qualified,
        format_location_with_base(&definition.location, base)
    )
}

fn format_span_list(spans: &BTreeSet<(usize, usize)>) -> String {
    let mut out = String::with_capacity(spans.len() * 4);
    for (i, &(start, end)) in spans.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        use std::fmt::Write as _;
        if start == end {
            let _ = write!(out, "{start}");
        } else {
            let _ = write!(out, "{start}-{end}");
        }
    }
    out
}

pub fn format_line_spans_with_base(
    file: &str,
    spans: &BTreeSet<(usize, usize)>,
    base: Option<&str>,
) -> String {
    format!(
        "{}:{}",
        display_with_base(file, base),
        format_span_list(spans)
    )
}

pub fn format_same_file_spans(spans: &BTreeSet<(usize, usize)>) -> String {
    format!(":{}", format_span_list(spans))
}

struct QuerySection {
    lines: Vec<String>,
    /// Cumulative byte lengths (including `\n`) for `lines[..shown]` so
    /// `body_bytes(shown)` is O(1) without resumming inside budget loops.
    prefix_bytes: Vec<usize>,
    empty: Option<&'static str>,
    singular: &'static str,
    plural: &'static str,
}

impl QuerySection {
    fn new(
        lines: Vec<String>,
        empty: Option<&'static str>,
        singular: &'static str,
        plural: &'static str,
    ) -> Self {
        let mut prefix_bytes = Vec::with_capacity(lines.len() + 1);
        prefix_bytes.push(0);
        let mut total = 0usize;
        for line in &lines {
            total += line.len() + 1;
            prefix_bytes.push(total);
        }
        Self {
            lines,
            prefix_bytes,
            empty,
            singular,
            plural,
        }
    }

    fn clip_note(&self, shown: usize) -> Option<String> {
        let missing = self.lines.len().saturating_sub(shown);
        (missing > 0).then(|| {
            let label = if missing == 1 {
                self.singular
            } else {
                self.plural
            };
            format!("  … +{missing} more {label}")
        })
    }

    fn clip_note_bytes(&self, shown: usize) -> usize {
        let missing = self.lines.len().saturating_sub(shown);
        if missing == 0 {
            return 0;
        }
        let label = if missing == 1 {
            self.singular
        } else {
            self.plural
        };
        let digits = (missing.ilog10() as usize) + 1;
        // `"  … +"` (7 UTF-8 bytes) + digits + `" more "` (6) + label + `'\n'` (1)
        "  … +".len() + digits + " more ".len() + label.len() + 1
    }

    fn body_bytes(&self, shown: usize) -> usize {
        self.prefix_bytes[shown]
    }

    fn rendered_bytes(&self, shown: usize) -> usize {
        if self.lines.is_empty() {
            return self.empty.map_or(0, |line| line.len() + 1);
        }
        self.body_bytes(shown) + self.clip_note_bytes(shown)
    }
}

fn total_query_bytes(header_bytes: usize, sections: &[QuerySection], shown: &[usize]) -> usize {
    header_bytes
        + sections
            .iter()
            .zip(shown)
            .map(|(section, &count)| section.rendered_bytes(count))
            .sum::<usize>()
}

/// Allocates `cap` across non-empty query sections so no single hub section
/// starves the others: Pass 1 gives each non-empty section up to an equal byte
/// share, and Pass 2 water-fills any leftover bytes across incomplete sections.
fn fit_query_sections(header_bytes: usize, sections: &[QuerySection], cap: usize) -> Vec<usize> {
    let usable = cap.saturating_sub(Report::CLIPPED.len());
    let all: Vec<usize> = sections.iter().map(|section| section.lines.len()).collect();
    if total_query_bytes(header_bytes, sections, &all) <= usable {
        return all;
    }
    let mut shown = vec![0usize; sections.len()];
    let non_empty: Vec<usize> = sections
        .iter()
        .enumerate()
        .filter_map(|(i, section)| (!section.lines.is_empty()).then_some(i))
        .collect();
    if non_empty.is_empty() {
        return shown;
    }
    let fixed: usize = header_bytes
        + sections
            .iter()
            .filter(|section| section.lines.is_empty())
            .map(|section| section.rendered_bytes(0))
            .sum::<usize>();
    let fair_share = usable.saturating_sub(fixed) / non_empty.len();
    let mut current_total = total_query_bytes(header_bytes, sections, &shown);
    let can_grow =
        |i: usize, shown: &[usize], current: usize, limit: Option<usize>| -> Option<usize> {
            if shown[i] >= sections[i].lines.len() {
                return None;
            }
            let before = sections[i].rendered_bytes(shown[i]);
            let after = sections[i].rendered_bytes(shown[i] + 1);
            if let Some(limit) = limit
                && after > limit
            {
                return None;
            }
            let next_total = current - before + after;
            (next_total <= usable).then_some(next_total)
        };
    // Pass 1: fair byte share per non-empty section.
    loop {
        let mut progress = false;
        for &i in &non_empty {
            if let Some(next_total) = can_grow(i, &shown, current_total, Some(fair_share)) {
                shown[i] += 1;
                current_total = next_total;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    // Pass 2: surplus water-fill, preferring whichever incomplete section has
    // shown the fewest body bytes so far.
    loop {
        let next = non_empty
            .iter()
            .copied()
            .filter_map(|i| {
                can_grow(i, &shown, current_total, None).map(|next_total| (i, next_total))
            })
            .min_by_key(|&(i, _)| (sections[i].body_bytes(shown[i]), shown[i], i));
        let Some((i, next_total)) = next else {
            break;
        };
        shown[i] += 1;
        current_total = next_total;
    }
    shown
}

/// Resolves the [`Workspace`] behind an [`Index`] via its recorded invocation
/// prefix (`index.justless`) so `query` and `path` can record code-graph
/// telemetry without changing their public signatures.
fn workspace_for_index(index: &Index) -> Option<Workspace> {
    let words = shlex::split(&index.justless)?;
    match words.as_slice() {
        [cmd] if cmd == "justless" => Workspace::discover(None).ok(),
        [cmd, flag, root] if cmd == "justless" && flag == "--root" => {
            Workspace::discover(Some(Path::new(root))).ok()
        }
        _ => None,
    }
}

/// The files `query --exclude GLOB` leaves out: a file a glob matches, or one
/// in a directory a glob matches, the way `find --glob '!GLOB'` leaves it out.
#[derive(Default)]
pub struct Exclude {
    matcher: Option<ignore::overrides::Override>,
}

impl Exclude {
    pub fn new(root: &Path, globs: &[&str]) -> Result<Self> {
        if globs.is_empty() {
            return Ok(Self::default());
        }
        let mut builder = ignore::overrides::OverrideBuilder::new(root);
        for glob in globs {
            ensure!(
                !glob.trim().is_empty(),
                "--exclude needs a glob, such as 'tests/**' or '*.test.ts'"
            );
            ensure!(
                !glob.starts_with('!'),
                "--exclude {glob}: name the files to leave out, without a leading `!`"
            );
            let pattern = from_root(glob);
            ensure!(
                pattern != "/",
                "--exclude {glob} names the whole workspace; name the files to leave out"
            );
            builder
                .add(&format!("!{pattern}"))
                .with_context(|| format!("invalid --exclude glob {glob}"))?;
        }
        let matcher = builder.build().context("invalid --exclude glob")?;
        Ok(Self {
            matcher: Some(matcher),
        })
    }

    pub fn keeps(&self, file: &str) -> bool {
        self.matcher
            .as_ref()
            .is_none_or(|matcher| !crate::find::touches(matcher, file, |found| found.is_ignore()))
    }
}

/// `glob` with a leading `./` spelled as `.gitignore` syntax spells the workspace
/// root, a leading `/`, since a glob that starts with `.` matches no path there.
pub(crate) fn from_root(glob: &str) -> Cow<'_, str> {
    let Some(mut rest) = glob.strip_prefix("./") else {
        return Cow::Borrowed(glob);
    };
    loop {
        rest = rest.trim_start_matches('/');
        match rest.strip_prefix("./") {
            Some(after) => rest = after,
            None => return Cow::Owned(format!("/{rest}")),
        }
    }
}

pub fn query(index: &Index, name: &str, view: &str, cap: usize, exclude: &Exclude) -> Result<()> {
    let (report, files) = query_report_with_files(index, name, view, cap, exclude)?;
    let text = report.into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    if let Some(workspace) = workspace_for_index(index) {
        justless_state::history::record_graph_files(
            &workspace,
            "query",
            text.len() as u64,
            files.iter().map(String::as_str),
        );
    }
    Ok(())
}

#[cfg(test)]
fn query_report(index: &Index, name: &str, view: &str, cap: usize) -> Result<Report> {
    query_report_with_files(index, name, view, cap, &Exclude::default()).map(|(report, _)| report)
}

/// Direct methods defined inside a Rust `trait` block (e.g. `Scanner::scan`
/// inside `pub trait Scanner`).
pub(crate) fn rust_trait_methods(index: &Index, trait_id: usize) -> Vec<usize> {
    let Some(def) = index.definitions.get(trait_id) else {
        return Vec::new();
    };
    if def.kind != "trait" || !def.location.file.ends_with(".rs") {
        return Vec::new();
    }
    let prefix = format!("{}::", def.qualified);
    let mut methods: Vec<usize> = index
        .at(&def.location)
        .into_iter()
        .filter(|&mid| {
            if mid == trait_id {
                return false;
            }
            let mdef = &index.definitions[mid];
            mdef.kind == "method"
                && mdef.location.start >= def.location.start
                && mdef.location.end <= def.location.end
                && mdef
                    .qualified
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains("::"))
        })
        .collect();
    methods.sort_unstable_by_key(|&mid| (index.definitions[mid].location.start, mid));
    methods
}

/// If `method_id` is a Rust method declared inside a `trait` block, returns
/// the enclosing trait's definition id.
pub(crate) fn parent_rust_trait(index: &Index, method_id: usize) -> Option<usize> {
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
pub(crate) fn is_trait_dispatch_edge(index: &Index, edge: &Edge) -> bool {
    if edge.kind != Kind::Method || !edge.inferred {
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

pub(crate) fn edge_relationship(index: &Index, edge: &Edge) -> &'static str {
    if is_trait_dispatch_edge(index, edge) {
        "dispatch"
    } else if index.is_c_cpp_header_impl_edge(edge) {
        "implementation"
    } else {
        relationship(edge.kind)
    }
}

fn short_trait_method(qualified: &str) -> &str {
    let Some((prefix, method)) = qualified.rsplit_once("::") else {
        return qualified;
    };
    let trait_name = prefix.rsplit("::").next().unwrap_or(prefix);
    let start = qualified.len() - trait_name.len() - 2 - method.len();
    &qualified[start..]
}

fn resolve_impl_type_def(
    index: &Index,
    trait_id: usize,
    impl_method_id: usize,
    keep: &impl Fn(&str) -> bool,
) -> Option<usize> {
    let impl_def = index.definitions.get(impl_method_id)?;
    let (type_prefix, _) = impl_def.qualified.rsplit_once("::")?;
    let type_short = type_prefix.rsplit("::").next().unwrap_or(type_prefix);
    let is_concrete_type =
        |def: &Definition| matches!(def.kind.as_str(), "struct" | "enum" | "union");

    // 1. Exact qualified match in the same file as the `impl` block.
    if let Some(tid) = index
        .at(&Location {
            file: impl_def.location.file.clone(),
            start: 1,
            end: usize::MAX,
        })
        .into_iter()
        .find(|&cand| {
            let def = &index.definitions[cand];
            def.qualified == type_prefix && is_concrete_type(def) && keep(&def.location.file)
        })
    {
        return Some(tid);
    }

    // 2. Exact qualified match anywhere in the index.
    if let Some((tid, _)) = index.definitions.iter().enumerate().find(|(_, def)| {
        def.qualified == type_prefix && is_concrete_type(def) && keep(&def.location.file)
    }) {
        return Some(tid);
    }

    // 3. Cross-module `impl Trait for ImportedType`: match the concrete type
    //    referenced at file scope on the nearest preceding `impl` header line.
    let impl_line = index
        .incoming(trait_id)
        .filter(|edge| {
            edge.from.is_none()
                && edge.kind == Kind::Reference
                && edge.location.file == impl_def.location.file
                && edge.location.start <= impl_def.declaration
        })
        .map(|edge| edge.location.start)
        .max()?;
    let mut matches: Vec<usize> = index
        .edges
        .iter()
        .filter(|edge| {
            edge.from.is_none()
                && edge.kind == Kind::Reference
                && edge.location.file == impl_def.location.file
                && edge.location.start >= impl_line
                && edge.location.start <= impl_def.declaration
        })
        .map(|edge| edge.to)
        .filter(|&cand| {
            let def = &index.definitions[cand];
            is_concrete_type(def)
                && keep(&def.location.file)
                && def.qualified.rsplit("::").next() == Some(type_short)
        })
        .collect();
    matches.sort_unstable();
    matches.dedup();
    (matches.len() == 1).then(|| matches[0])
}

fn query_report_with_files(
    index: &Index,
    name: &str,
    view: &str,
    cap: usize,
    exclude: &Exclude,
) -> Result<(Report, BTreeSet<String>)> {
    let keep = |file: &str| exclude.keeps(file);
    let id = index.select_where(name, keep)?;
    if let Some(module_info) = index.rust_module_info(id, keep) {
        return Ok(query_module_report_with_files(
            index,
            id,
            module_info,
            view,
            cap,
            keep,
        ));
    }
    let mut report = Report::new(cap);
    let mut files = BTreeSet::new();
    files.insert(index.definitions[id].location.file.clone());
    let header = describe(&index.definitions[id]);
    if view == "definition" {
        report.line(&header);
        return Ok((report, files));
    }

    enum TraitHighlight {
        ImplementedBy(usize),
        DispatchTarget {
            trait_method_id: usize,
            impl_method_id: usize,
        },
        Implements(usize),
    }

    let is_rust_trait = index.definitions[id].kind == "trait"
        && index.definitions[id].location.file.ends_with(".rs");
    let trait_methods = if is_rust_trait {
        rust_trait_methods(index, id)
    } else {
        Vec::new()
    };

    // Parent trait methods when querying a concrete `impl Trait for Type` method.
    let mut parent_trait_methods: Vec<usize> = index
        .incoming(id)
        .filter(|edge| is_trait_dispatch_edge(index, edge))
        .filter_map(|edge| edge.from)
        .filter(|&tm_id| keep(&index.definitions[tm_id].location.file))
        .collect();
    parent_trait_methods.sort_unstable_by_key(|&tm_id| {
        let def = &index.definitions[tm_id];
        (def.location.file.as_str(), def.location.start, tm_id)
    });
    parent_trait_methods.dedup();

    // Trait-level implementations section (`implemented by` / `possible dispatch →`)
    // or concrete trait-impl parent section (`implements`).
    let trait_highlights: Option<Vec<TraitHighlight>> = if is_rust_trait
        && matches!(view, "references" | "dependencies" | "all")
    {
        let mut dispatches: Vec<(usize, usize, Option<usize>)> = Vec::new();
        let mut seen_dispatch = HashSet::new();
        for &tm_id in &trait_methods {
            for edge in index.outgoing(tm_id) {
                if is_trait_dispatch_edge(index, edge)
                    && keep(&index.definitions[edge.to].location.file)
                    && seen_dispatch.insert((tm_id, edge.to))
                {
                    let type_id = resolve_impl_type_def(index, id, edge.to, &keep);
                    dispatches.push((tm_id, edge.to, type_id));
                }
            }
        }
        dispatches.sort_by(|&(tm_a, imp_a, _), &(tm_b, imp_b, _)| {
            let da = &index.definitions[imp_a];
            let db = &index.definitions[imp_b];
            (da.location.file.as_str(), da.location.start, imp_a, tm_a).cmp(&(
                db.location.file.as_str(),
                db.location.start,
                imp_b,
                tm_b,
            ))
        });
        if dispatches.is_empty() {
            None
        } else {
            let mut items = Vec::with_capacity(dispatches.len() * 2);
            let mut seen_types = HashSet::new();
            for (tm_id, impl_method_id, type_id) in dispatches {
                if let Some(tid) = type_id
                    && seen_types.insert(tid)
                {
                    items.push(TraitHighlight::ImplementedBy(tid));
                }
                items.push(TraitHighlight::DispatchTarget {
                    trait_method_id: tm_id,
                    impl_method_id,
                });
            }
            Some(items)
        }
    } else if !parent_trait_methods.is_empty() && matches!(view, "references" | "callers" | "all") {
        Some(
            parent_trait_methods
                .iter()
                .copied()
                .map(TraitHighlight::Implements)
                .collect(),
        )
    } else {
        None
    };

    type IncomingKey<'a> = (Option<usize>, &'static str, bool, &'a str, Option<&'a str>);
    type OutgoingKey<'a> = (usize, &'static str, bool, &'a str);

    let incoming_groups = if matches!(view, "references" | "callers" | "all") {
        let mut groups: Vec<(IncomingKey<'_>, BTreeSet<(usize, usize)>)> = Vec::new();
        let mut by_key: HashMap<IncomingKey<'_>, usize> = HashMap::new();
        fn push_incoming<'a>(
            groups: &mut Vec<(IncomingKey<'a>, BTreeSet<(usize, usize)>)>,
            by_key: &mut HashMap<IncomingKey<'a>, usize>,
            key: IncomingKey<'a>,
            loc: &Location,
        ) {
            let slot = *by_key.entry(key).or_insert_with(|| {
                let pos = groups.len();
                groups.push((key, BTreeSet::new()));
                pos
            });
            groups[slot].1.insert((loc.start, loc.end));
        }
        for edge in index.incoming(id).filter(|edge| {
            (view != "callers" || is_call(edge.kind) || edge.kind == Kind::Route)
                && keep(&edge.location.file)
        }) {
            // When `implements <Trait::method>` is already emitted for a concrete
            // trait-impl method, omit the redundant raw `possible dispatch from
            // Trait::method` line and surface its trait callers below instead.
            if !parent_trait_methods.is_empty() && is_trait_dispatch_edge(index, edge) {
                continue;
            }
            let key = (
                edge.from,
                edge_relationship(index, edge),
                edge.inferred,
                edge.location.file.as_str(),
                None,
            );
            push_incoming(&mut groups, &mut by_key, key, &edge.location);
        }
        // Surface callers via `&dyn Trait` / `<T: Trait>` when querying a concrete
        // trait-impl method (e.g. `query Worker::scan`).
        for &tm_id in &parent_trait_methods {
            let via = short_trait_method(&index.definitions[tm_id].qualified);
            for caller_edge in index.incoming(tm_id) {
                if !is_call(caller_edge.kind)
                    || is_trait_dispatch_edge(index, caller_edge)
                    || caller_edge.from == Some(id)
                    || !keep(&caller_edge.location.file)
                {
                    continue;
                }
                let key = (
                    caller_edge.from,
                    "dispatch call",
                    true,
                    caller_edge.location.file.as_str(),
                    Some(via),
                );
                push_incoming(&mut groups, &mut by_key, key, &caller_edge.location);
            }
        }
        // When querying a Rust trait with `--view callers`, surface callers of its
        // trait methods (`&dyn Trait` / `<T: Trait>` calls).
        if is_rust_trait && view == "callers" {
            for &tm_id in &trait_methods {
                let via = short_trait_method(&index.definitions[tm_id].qualified);
                for caller_edge in index.incoming(tm_id) {
                    if !is_call(caller_edge.kind)
                        || is_trait_dispatch_edge(index, caller_edge)
                        || !keep(&caller_edge.location.file)
                    {
                        continue;
                    }
                    let key = (
                        caller_edge.from,
                        "call",
                        caller_edge.inferred,
                        caller_edge.location.file.as_str(),
                        Some(via),
                    );
                    push_incoming(&mut groups, &mut by_key, key, &caller_edge.location);
                }
            }
        }
        // Surface callers via a bridged C/C++ header declaration when querying
        // its out-of-line implementation, or direct implementation callers when
        // querying the header declaration.
        if let Some(peer_id) = index
            .c_cpp_decl_of(id)
            .or_else(|| index.c_cpp_impl_of(id))
            .filter(|&peer| keep(&index.definitions[peer].location.file))
        {
            let via = index.definitions[peer_id].qualified.as_str();
            for caller_edge in index.incoming(peer_id) {
                if (view == "callers"
                    && !is_call(caller_edge.kind)
                    && caller_edge.kind != Kind::Route)
                    || index.is_c_cpp_header_impl_edge(caller_edge)
                    || caller_edge.from == Some(id)
                    || !keep(&caller_edge.location.file)
                {
                    continue;
                }
                let key = (
                    caller_edge.from,
                    edge_relationship(index, caller_edge),
                    caller_edge.inferred,
                    caller_edge.location.file.as_str(),
                    Some(via),
                );
                push_incoming(&mut groups, &mut by_key, key, &caller_edge.location);
            }
        }
        Some(groups)
    } else {
        None
    };

    let def_file = index.definitions[id].location.file.as_str();
    let outgoing_groups = if matches!(view, "dependencies" | "all") {
        let mut groups: Vec<(OutgoingKey<'_>, BTreeSet<(usize, usize)>)> = Vec::new();
        let mut by_key: HashMap<OutgoingKey<'_>, usize> = HashMap::new();
        for edge in index
            .outgoing(id)
            .filter(|edge| keep(&index.definitions[edge.to].location.file))
        {
            let key = (
                edge.to,
                edge_relationship(index, edge),
                edge.inferred,
                edge.location.file.as_str(),
            );
            let slot = *by_key.entry(key).or_insert_with(|| {
                let pos = groups.len();
                groups.push((key, BTreeSet::new()));
                pos
            });
            groups[slot]
                .1
                .insert((edge.location.start, edge.location.end));
        }
        Some(groups)
    } else {
        None
    };

    let related_tests = if matches!(view, "tests" | "all") {
        Some(index.related_tests_where(id, 16, keep))
    } else {
        None
    };

    // Collect every rendered file path occurrence inside the body sections so we
    // can hoist a deep `>= 2`-segment shared directory prefix when strictly smaller.
    let mut section_paths: Vec<&str> = Vec::new();
    if let Some(items) = &trait_highlights {
        for item in items {
            let target_id = match *item {
                TraitHighlight::ImplementedBy(tid) => tid,
                TraitHighlight::DispatchTarget { impl_method_id, .. } => impl_method_id,
                TraitHighlight::Implements(tm_id) => tm_id,
            };
            section_paths.push(index.definitions[target_id].location.file.as_str());
        }
    }
    if let Some(groups) = &incoming_groups {
        for &((_, _, _, file, _), _) in groups {
            section_paths.push(file);
        }
    }
    if let Some(groups) = &outgoing_groups {
        for &((to, _, _, file), _) in groups {
            section_paths.push(index.definitions[to].location.file.as_str());
            if file != def_file {
                section_paths.push(file);
            }
        }
    }
    if let Some(tests) = &related_tests {
        for &(test_id, _, _) in tests {
            section_paths.push(index.definitions[test_id].location.file.as_str());
        }
    }

    let build_sections = |base: Option<&str>| -> Vec<QuerySection> {
        let mut sections = Vec::with_capacity(4);
        if let Some(items) = &trait_highlights {
            let lines = items
                .iter()
                .map(|item| match *item {
                    TraitHighlight::ImplementedBy(tid) => {
                        format!(
                            "  implemented by {}",
                            describe_with_base(&index.definitions[tid], base)
                        )
                    }
                    TraitHighlight::DispatchTarget {
                        trait_method_id,
                        impl_method_id,
                    } => {
                        let via = short_trait_method(&index.definitions[trait_method_id].qualified);
                        format!(
                            "  possible dispatch → {} (for {via})",
                            describe_with_base(&index.definitions[impl_method_id], base)
                        )
                    }
                    TraitHighlight::Implements(tm_id) => {
                        format!(
                            "  implements {}",
                            describe_with_base(&index.definitions[tm_id], base)
                        )
                    }
                })
                .collect();
            let (singular, plural) = if is_rust_trait {
                ("implementation", "implementations")
            } else {
                ("trait method", "trait methods")
            };
            sections.push(QuerySection::new(lines, None, singular, plural));
        }
        if let Some(groups) = &incoming_groups {
            let lines = groups
                .iter()
                .map(|((from, kind, inferred, file, via), spans)| {
                    let owner = from
                        .map(|owner_id| index.definitions[owner_id].qualified.as_str())
                        .unwrap_or("file scope");
                    let confidence = if *inferred { "possible " } else { "" };
                    let loc = format_line_spans_with_base(file, spans, base);
                    match via {
                        Some(via_name) => {
                            format!("  {confidence}{kind} from {owner} at {loc} (via {via_name})")
                        }
                        None => format!("  {confidence}{kind} from {owner} at {loc}"),
                    }
                })
                .collect();
            let (singular, plural) = if view == "callers" {
                ("caller", "callers")
            } else {
                ("reference", "references")
            };
            sections.push(QuerySection::new(
                lines,
                Some("  No matching references found."),
                singular,
                plural,
            ));
        }
        if let Some(groups) = &outgoing_groups {
            let lines = groups
                .iter()
                .map(|((to, kind, inferred, file), spans)| {
                    let confidence = if *inferred { "possible " } else { "" };
                    let origin = if *file == def_file {
                        format_same_file_spans(spans)
                    } else {
                        format_line_spans_with_base(file, spans, base)
                    };
                    format!(
                        "  {confidence}{kind} → {} (from {origin})",
                        describe_with_base(&index.definitions[*to], base),
                    )
                })
                .collect();
            sections.push(QuerySection::new(lines, None, "dependency", "dependencies"));
        }
        if let Some(tests) = &related_tests {
            let lines = tests
                .iter()
                .map(|&(test_id, hops, inferred)| {
                    let confidence = if inferred { "possible " } else { "" };
                    format!(
                        "  {confidence}related test ({hops} call hops): {}",
                        describe_with_base(&index.definitions[test_id], base)
                    )
                })
                .collect();
            sections.push(QuerySection::new(
                lines,
                Some("  No related tests found in indexed calls."),
                "related test",
                "related tests",
            ));
        }
        sections
    };

    let mut base_line: Option<String> = None;
    let mut sections = build_sections(None);
    let header_bytes = header.len() + 1;
    let mut shown = fit_query_sections(header_bytes, &sections, cap);

    if let Some(prefix) = hoistable_dir_prefix(&section_paths, "  base: ") {
        let candidate_base = format!("  base: {prefix}");
        let candidate_sections = build_sections(Some(&prefix));
        let candidate_header_bytes = header.len() + 1 + candidate_base.len() + 1;
        let candidate_shown = fit_query_sections(candidate_header_bytes, &candidate_sections, cap);
        let plain_total = total_query_bytes(header_bytes, &sections, &shown);
        let hoisted_total = total_query_bytes(
            candidate_header_bytes,
            &candidate_sections,
            &candidate_shown,
        );
        let plain_items: usize = shown.iter().sum();
        let hoisted_items: usize = candidate_shown.iter().sum();
        if hoisted_items > plain_items
            || (hoisted_items == plain_items && hoisted_total < plain_total)
        {
            base_line = Some(candidate_base);
            sections = candidate_sections;
            shown = candidate_shown;
        }
    }

    report.line(&header);
    if let Some(line) = &base_line {
        report.line(line);
    }
    let mut rendered_counts = Vec::with_capacity(sections.len());
    for (section, &count) in sections.iter().zip(&shown) {
        if report.clipped {
            rendered_counts.push(0);
            break;
        }
        if section.lines.is_empty() {
            if let Some(empty) = section.empty {
                report.line(empty);
            }
            rendered_counts.push(0);
            continue;
        }
        let mut emitted = 0usize;
        for line in &section.lines[..count] {
            report.line(line);
            emitted += 1;
            if report.clipped {
                break;
            }
        }
        rendered_counts.push(emitted);
        if !report.clipped
            && let Some(note) = section.clip_note(count)
        {
            report.line(note);
        }
    }
    let mut sec_idx = 0usize;
    if let Some(items) = &trait_highlights {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for item in &items[..emitted] {
            let target_id = match *item {
                TraitHighlight::ImplementedBy(tid) => tid,
                TraitHighlight::DispatchTarget { impl_method_id, .. } => impl_method_id,
                TraitHighlight::Implements(tm_id) => tm_id,
            };
            files.insert(index.definitions[target_id].location.file.clone());
        }
        sec_idx += 1;
    }
    if let Some(groups) = &incoming_groups {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &((from, _, _, file, _), _) in &groups[..emitted] {
            files.insert(file.to_owned());
            if let Some(owner_id) = from {
                files.insert(index.definitions[owner_id].location.file.clone());
            }
        }
        sec_idx += 1;
    }
    if let Some(groups) = &outgoing_groups {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &((to, _, _, file), _) in &groups[..emitted] {
            files.insert(index.definitions[to].location.file.clone());
            files.insert(file.to_owned());
        }
        sec_idx += 1;
    }
    if let Some(tests) = &related_tests {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &(test_id, _, _) in &tests[..emitted] {
            files.insert(index.definitions[test_id].location.file.clone());
        }
    }
    Ok((report, files))
}

fn is_test_module_member(def: &Definition, module_prefix: &str) -> bool {
    if def.test {
        return true;
    }
    let rel = def
        .qualified
        .strip_prefix(module_prefix)
        .unwrap_or(&def.qualified);
    rel == "tests"
        || rel == "test"
        || rel.starts_with("tests::")
        || rel.starts_with("test::")
        || rel.contains("::tests::")
        || rel.contains("::test::")
        || rel.ends_with("::tests")
        || rel.ends_with("::test")
}

fn relationship_rank(rel: &str) -> u8 {
    match rel {
        "call" | "dispatch" | "implementation" => 0,
        "HTTP route" => 1,
        "SQL relation" => 2,
        "reference" => 3,
        "import" => 4,
        _ => 5,
    }
}

fn module_kind_rank(kind: &str) -> u8 {
    match kind {
        "function" | "struct" | "enum" | "trait" | "trait alias" | "union" | "type" | "macro" => 0,
        "module" => 1,
        "method" | "constructor" => 2,
        _ => 3,
    }
}

fn format_module_targets(targets: &BTreeSet<String>) -> String {
    if targets.is_empty() {
        return String::new();
    }
    let mut out = String::from(" → ");
    for (i, name) in targets.iter().take(3).enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(name);
    }
    if targets.len() > 3 {
        use std::fmt::Write as _;
        let _ = write!(out, " (+{})", targets.len() - 3);
    }
    out
}

fn query_module_report_with_files(
    index: &Index,
    id: usize,
    module_info: RustModuleInfo,
    view: &str,
    cap: usize,
    keep: impl Fn(&str) -> bool,
) -> (Report, BTreeSet<String>) {
    let mut report = Report::new(cap);
    let mut files = BTreeSet::new();
    files.insert(index.definitions[id].location.file.clone());
    files.insert(module_info.root_file.clone());

    let header = describe(&index.definitions[id]);
    let extra_files = module_info.files.len().saturating_sub(1);
    let file_line = if extra_files == 0 {
        format!("  file: {}", display_path(&module_info.root_file))
    } else {
        let noun = if extra_files == 1 {
            "submodule file"
        } else {
            "submodule files"
        };
        format!(
            "  file: {} (+{extra_files} {noun})",
            display_path(&module_info.root_file)
        )
    };
    if view == "definition" {
        report.line(&header);
        report.line(&file_line);
        return (report, files);
    }

    let module_prefix = format!("{}::", index.definitions[id].qualified);
    let mut module_ids: HashSet<usize> = module_info.members.iter().copied().collect();
    module_ids.insert(id);

    // Count external references per member so key public API symbols rank first.
    let mut external_ref_counts: HashMap<usize, usize> = HashMap::new();
    let mut direct_top_by_name: HashMap<&str, usize> = HashMap::new();
    for &member_id in &module_info.members {
        let def = &index.definitions[member_id];
        if !is_test_module_member(def, &module_prefix)
            && let Some(rel) = def.qualified.strip_prefix(&module_prefix)
            && !rel.contains("::")
        {
            direct_top_by_name.entry(rel).or_insert(member_id);
        }
    }

    type ModIncomingKey<'a> = (Option<usize>, &'static str, bool, &'a str);
    type ModIncomingGroup<'a> = (
        ModIncomingKey<'a>,
        BTreeSet<(usize, usize)>,
        BTreeSet<String>,
    );
    let mut all_incoming_targets = Vec::with_capacity(module_info.members.len() + 1);
    all_incoming_targets.push(id);
    all_incoming_targets.extend(module_info.members.iter().copied());

    let incoming_groups: Option<Vec<ModIncomingGroup<'_>>> =
        if matches!(view, "references" | "callers" | "all") {
            let mut groups: Vec<ModIncomingGroup<'_>> = Vec::new();
            let mut by_key: HashMap<ModIncomingKey<'_>, usize> = HashMap::new();
            for &target_id in &all_incoming_targets {
                for edge in index.incoming(target_id) {
                    if !keep(&edge.location.file) {
                        continue;
                    }
                    let external = match edge.from {
                        Some(from) => !module_ids.contains(&from),
                        None => !module_info.files.contains(&edge.location.file),
                    };
                    if !external {
                        continue;
                    }
                    if target_id != id {
                        *external_ref_counts.entry(target_id).or_default() += 1;
                        if let Some(rel) = index.definitions[target_id]
                            .qualified
                            .strip_prefix(&module_prefix)
                            && let Some((owner, _)) = rel.split_once("::")
                            && let Some(&owner_id) = direct_top_by_name.get(owner)
                            && index.definitions[owner_id].kind != "module"
                        {
                            *external_ref_counts.entry(owner_id).or_default() += 1;
                        }
                    }
                    if view == "callers" && !is_call(edge.kind) && edge.kind != Kind::Route {
                        continue;
                    }
                    let key = (
                        edge.from,
                        edge_relationship(index, edge),
                        edge.inferred,
                        edge.location.file.as_str(),
                    );
                    let slot = *by_key.entry(key).or_insert_with(|| {
                        let pos = groups.len();
                        groups.push((key, BTreeSet::new(), BTreeSet::new()));
                        pos
                    });
                    groups[slot]
                        .1
                        .insert((edge.location.start, edge.location.end));
                    if target_id != id
                        && let Some(rel) = index.definitions[target_id]
                            .qualified
                            .strip_prefix(&module_prefix)
                    {
                        groups[slot].2.insert(rel.to_owned());
                    }
                }
            }
            groups.sort_by(|a, b| {
                let ((from_a, rel_a, inf_a, file_a), spans_a, _) = a;
                let ((from_b, rel_b, inf_b, file_b), spans_b, _) = b;
                let test_a = from_a.is_some_and(|owner| index.definitions[owner].test);
                let test_b = from_b.is_some_and(|owner| index.definitions[owner].test);
                let name_a = from_a
                    .map(|owner| index.definitions[owner].qualified.as_str())
                    .unwrap_or("");
                let name_b = from_b
                    .map(|owner| index.definitions[owner].qualified.as_str())
                    .unwrap_or("");
                let min_a = spans_a.iter().next().copied().unwrap_or((0, 0));
                let min_b = spans_b.iter().next().copied().unwrap_or((0, 0));
                (
                    test_a,
                    *inf_a,
                    relationship_rank(rel_a),
                    *file_a,
                    min_a,
                    name_a,
                )
                    .cmp(&(
                        test_b,
                        *inf_b,
                        relationship_rank(rel_b),
                        *file_b,
                        min_b,
                        name_b,
                    ))
            });
            Some(groups)
        } else {
            None
        };

    // Defined/exported symbols summary (for `all` view).
    let defined_symbols: Option<Vec<(usize, &str)>> = if view == "all" {
        let multi_file = module_info.files.len() > 1;
        let mut items: Vec<(usize, &str, usize)> = module_info
            .members
            .iter()
            .copied()
            .filter_map(|member_id| {
                let def = &index.definitions[member_id];
                if is_test_module_member(def, &module_prefix) {
                    return None;
                }
                let rel = def.qualified.strip_prefix(&module_prefix)?;
                let ext_refs = external_ref_counts.get(&member_id).copied().unwrap_or(0);
                let is_direct = !rel.contains("::");
                let owner_is_type = rel
                    .split("::")
                    .next()
                    .and_then(|owner| direct_top_by_name.get(owner))
                    .is_some_and(|&owner_id| index.definitions[owner_id].kind != "module");
                let is_used_submod_item = multi_file
                    && ext_refs > 0
                    && rel.matches("::").count() == 1
                    && def.kind != "module"
                    && !owner_is_type;
                (is_direct || is_used_submod_item).then_some((member_id, rel, ext_refs))
            })
            .collect();
        items.sort_by(|&(id_a, _, ext_a), &(id_b, _, ext_b)| {
            let def_a = &index.definitions[id_a];
            let def_b = &index.definitions[id_b];
            (
                Reverse(ext_a > 0),
                module_kind_rank(&def_a.kind),
                Reverse(ext_a),
                def_a.location.file.as_str(),
                def_a.location.start,
                id_a,
            )
                .cmp(&(
                    Reverse(ext_b > 0),
                    module_kind_rank(&def_b.kind),
                    Reverse(ext_b),
                    def_b.location.file.as_str(),
                    def_b.location.start,
                    id_b,
                ))
        });
        Some(items.into_iter().map(|(mid, rel, _)| (mid, rel)).collect())
    } else {
        None
    };

    type OutgoingKey<'a> = (usize, &'static str, bool, &'a str);
    let outgoing_groups = if matches!(view, "dependencies" | "all") {
        let mut groups: Vec<(OutgoingKey<'_>, BTreeSet<(usize, usize)>)> = Vec::new();
        let mut by_key: HashMap<OutgoingKey<'_>, usize> = HashMap::new();
        for &member_id in &module_info.members {
            if is_test_module_member(&index.definitions[member_id], &module_prefix) {
                continue;
            }
            for edge in index.outgoing(member_id) {
                if module_ids.contains(&edge.to)
                    || !keep(&index.definitions[edge.to].location.file)
                    || !keep(&edge.location.file)
                {
                    continue;
                }
                let key = (
                    edge.to,
                    edge_relationship(index, edge),
                    edge.inferred,
                    edge.location.file.as_str(),
                );
                let slot = *by_key.entry(key).or_insert_with(|| {
                    let pos = groups.len();
                    groups.push((key, BTreeSet::new()));
                    pos
                });
                groups[slot]
                    .1
                    .insert((edge.location.start, edge.location.end));
            }
        }
        groups.sort_by(|a, b| {
            let ((to_a, rel_a, inf_a, file_a), spans_a) = a;
            let ((to_b, rel_b, inf_b, file_b), spans_b) = b;
            let min_a = spans_a.iter().next().copied().unwrap_or((0, 0));
            let min_b = spans_b.iter().next().copied().unwrap_or((0, 0));
            (
                *inf_a,
                relationship_rank(rel_a),
                index.definitions[*to_a].qualified.as_str(),
                *file_a,
                min_a,
            )
                .cmp(&(
                    *inf_b,
                    relationship_rank(rel_b),
                    index.definitions[*to_b].qualified.as_str(),
                    *file_b,
                    min_b,
                ))
        });
        Some(groups)
    } else {
        None
    };

    // Related tests: `(test_id, Option<hops>, inferred)` where `None` is an
    // in-module test and `Some(hops)` is an external test reaching the module.
    let related_tests: Option<Vec<(usize, Option<usize>, bool)>> =
        if matches!(view, "tests" | "all") {
            let mut in_module: Vec<usize> = module_info
                .members
                .iter()
                .copied()
                .filter(|&member_id| index.definitions[member_id].test)
                .collect();
            in_module.sort_by(|&a, &b| {
                let da = &index.definitions[a];
                let db = &index.definitions[b];
                (da.location.file.as_str(), da.location.start, a).cmp(&(
                    db.location.file.as_str(),
                    db.location.start,
                    b,
                ))
            });
            let in_module_set: HashSet<usize> = in_module.iter().copied().collect();
            let mut seeds = Vec::with_capacity(module_info.members.len() + 1);
            seeds.push(id);
            for &member_id in &module_info.members {
                if !is_test_module_member(&index.definitions[member_id], &module_prefix) {
                    seeds.push(member_id);
                }
            }
            let external =
                index.related_tests_from_seeds_where(&seeds, &[], &in_module_set, 16, &keep);

            let mut combined = Vec::with_capacity(in_module.len() + external.len());
            if in_module.len() > 8 && !external.is_empty() {
                for &tid in &in_module[..8] {
                    combined.push((tid, None, false));
                }
                let ext_head = external.len().min(8);
                for &(tid, hops, inferred) in &external[..ext_head] {
                    combined.push((tid, Some(hops), inferred));
                }
                for &tid in &in_module[8..] {
                    combined.push((tid, None, false));
                }
                for &(tid, hops, inferred) in &external[ext_head..] {
                    combined.push((tid, Some(hops), inferred));
                }
            } else {
                for &tid in &in_module {
                    combined.push((tid, None, false));
                }
                for &(tid, hops, inferred) in &external {
                    combined.push((tid, Some(hops), inferred));
                }
            }
            Some(combined)
        } else {
            None
        };

    // Collect every rendered file path occurrence in the body sections for
    // optional `  base: <prefix>` path hoisting.
    let root_file = module_info.root_file.as_str();
    let mut section_paths: Vec<&str> = Vec::new();
    if let Some(items) = &defined_symbols {
        for &(member_id, _) in items {
            let file = index.definitions[member_id].location.file.as_str();
            if file != root_file {
                section_paths.push(file);
            }
        }
    }
    if let Some(groups) = &incoming_groups {
        for &((_, _, _, file), _, _) in groups {
            section_paths.push(file);
        }
    }
    if let Some(groups) = &outgoing_groups {
        for &((to, _, _, file), _) in groups {
            section_paths.push(index.definitions[to].location.file.as_str());
            if file != root_file {
                section_paths.push(file);
            }
        }
    }
    if let Some(tests) = &related_tests {
        for &(test_id, _, _) in tests {
            section_paths.push(index.definitions[test_id].location.file.as_str());
        }
    }

    let build_sections = |base: Option<&str>| -> Vec<QuerySection> {
        let mut sections = Vec::with_capacity(4);
        if let Some(items) = &defined_symbols {
            let lines = items
                .iter()
                .map(|&(member_id, rel)| {
                    let def = &index.definitions[member_id];
                    let loc = if def.location.file == root_file {
                        if def.location.start == def.location.end {
                            format!(":{}", def.location.start)
                        } else {
                            format!(":{}-{}", def.location.start, def.location.end)
                        }
                    } else {
                        format_location_with_base(&def.location, base)
                    };
                    format!("  defines {rel} [{}] at {loc}", def.kind)
                })
                .collect();
            sections.push(QuerySection::new(lines, None, "definition", "definitions"));
        }
        if let Some(groups) = &incoming_groups {
            let lines = groups
                .iter()
                .map(|((from, kind, inferred, file), spans, targets)| {
                    let owner = from
                        .map(|owner_id| index.definitions[owner_id].qualified.as_str())
                        .unwrap_or("file scope");
                    let confidence = if *inferred { "possible " } else { "" };
                    let target_suffix = format_module_targets(targets);
                    format!(
                        "  {confidence}{kind} from {owner} at {}{target_suffix}",
                        format_line_spans_with_base(file, spans, base),
                    )
                })
                .collect();
            let (singular, plural) = if view == "callers" {
                ("caller", "callers")
            } else {
                ("reference", "references")
            };
            sections.push(QuerySection::new(
                lines,
                Some("  No matching references found."),
                singular,
                plural,
            ));
        }
        if let Some(groups) = &outgoing_groups {
            let lines = groups
                .iter()
                .map(|((to, kind, inferred, file), spans)| {
                    let confidence = if *inferred { "possible " } else { "" };
                    let origin = if *file == root_file {
                        format_same_file_spans(spans)
                    } else {
                        format_line_spans_with_base(file, spans, base)
                    };
                    format!(
                        "  {confidence}{kind} → {} (from {origin})",
                        describe_with_base(&index.definitions[*to], base),
                    )
                })
                .collect();
            sections.push(QuerySection::new(lines, None, "dependency", "dependencies"));
        }
        if let Some(tests) = &related_tests {
            let lines = tests
                .iter()
                .map(|&(test_id, hops, inferred)| match hops {
                    None => format!(
                        "  related test (in module): {}",
                        describe_with_base(&index.definitions[test_id], base)
                    ),
                    Some(hops) => {
                        let confidence = if inferred { "possible " } else { "" };
                        format!(
                            "  {confidence}related test ({hops} call hops): {}",
                            describe_with_base(&index.definitions[test_id], base)
                        )
                    }
                })
                .collect();
            sections.push(QuerySection::new(
                lines,
                Some("  No related tests found in indexed calls."),
                "related test",
                "related tests",
            ));
        }
        sections
    };

    let mut base_line: Option<String> = None;
    let mut sections = build_sections(None);
    let header_bytes = header.len() + 1 + file_line.len() + 1;
    let mut shown = fit_query_sections(header_bytes, &sections, cap);

    if let Some(prefix) = hoistable_dir_prefix(&section_paths, "  base: ") {
        let candidate_base = format!("  base: {prefix}");
        let candidate_sections = build_sections(Some(&prefix));
        let candidate_header_bytes = header_bytes + candidate_base.len() + 1;
        let candidate_shown = fit_query_sections(candidate_header_bytes, &candidate_sections, cap);
        let plain_total = total_query_bytes(header_bytes, &sections, &shown);
        let hoisted_total = total_query_bytes(
            candidate_header_bytes,
            &candidate_sections,
            &candidate_shown,
        );
        let plain_items: usize = shown.iter().sum();
        let hoisted_items: usize = candidate_shown.iter().sum();
        if hoisted_items > plain_items
            || (hoisted_items == plain_items && hoisted_total < plain_total)
        {
            base_line = Some(candidate_base);
            sections = candidate_sections;
            shown = candidate_shown;
        }
    }

    report.line(&header);
    report.line(&file_line);
    if let Some(line) = &base_line {
        report.line(line);
    }
    let mut rendered_counts = Vec::with_capacity(sections.len());
    for (section, &count) in sections.iter().zip(&shown) {
        if report.clipped {
            rendered_counts.push(0);
            break;
        }
        if section.lines.is_empty() {
            if let Some(empty) = section.empty {
                report.line(empty);
            }
            rendered_counts.push(0);
            continue;
        }
        let mut emitted = 0usize;
        for line in &section.lines[..count] {
            report.line(line);
            emitted += 1;
            if report.clipped {
                break;
            }
        }
        rendered_counts.push(emitted);
        if !report.clipped
            && let Some(note) = section.clip_note(count)
        {
            report.line(note);
        }
    }

    let mut sec_idx = 0usize;
    if let Some(items) = &defined_symbols {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &(member_id, _) in &items[..emitted] {
            files.insert(index.definitions[member_id].location.file.clone());
        }
        sec_idx += 1;
    }
    if let Some(groups) = &incoming_groups {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &((from, _, _, file), _, _) in &groups[..emitted] {
            files.insert(file.to_owned());
            if let Some(owner_id) = from {
                files.insert(index.definitions[owner_id].location.file.clone());
            }
        }
        sec_idx += 1;
    }
    if let Some(groups) = &outgoing_groups {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &((to, _, _, file), _) in &groups[..emitted] {
            files.insert(index.definitions[to].location.file.clone());
            files.insert(file.to_owned());
        }
        sec_idx += 1;
    }
    if let Some(tests) = &related_tests {
        let emitted = rendered_counts.get(sec_idx).copied().unwrap_or(0);
        for &(test_id, _, _) in &tests[..emitted] {
            files.insert(index.definitions[test_id].location.file.clone());
        }
    }
    (report, files)
}

pub fn relationship(kind: Kind) -> &'static str {
    match kind {
        Kind::Call | Kind::Method => "call",
        Kind::Reference => "reference",
        Kind::Import => "import",
        Kind::Route => "HTTP route",
        Kind::Data => "SQL relation",
    }
}

pub fn path(index: &Index, from: &str, to: &str, cap: usize) -> Result<()> {
    let (report, files) = path_report_with_files(index, from, to, cap)?;
    let text = report.into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    if let Some(workspace) = workspace_for_index(index) {
        justless_state::history::record_graph_files(
            &workspace,
            "path",
            text.len() as u64,
            files.iter().map(String::as_str),
        );
    }
    Ok(())
}

#[cfg(test)]
fn path_report(index: &Index, from: &str, to: &str, cap: usize) -> Result<Report> {
    path_report_with_files(index, from, to, cap).map(|(report, _)| report)
}

/// Incoming edge count above which a symbol is treated as an ultra-high-degree
/// infrastructure hub (e.g. `Workspace`, `Location`, `Stream`) avoided as an
/// intermediate node whenever a non-mega-hub path exists.
const PATH_MEGA_HUB_IN_DEGREE: usize = 64;
/// Incoming edge count above which an intermediate node incurs a soft generic
/// hub penalty so lower-degree domain bridges win.
const PATH_SOFT_HUB_IN_DEGREE: usize = 16;
/// Universal utility / context / error type names discouraged as intermediate
/// bridge nodes even in smaller repositories.
const PATH_GENERIC_BRIDGE_NAMES: &[&str] = &[
    "Workspace",
    "Error",
    "Result",
    "Display",
    "Context",
    "Config",
    "Settings",
    "Location",
    "Logger",
    "Log",
];

fn is_test_definition(def: &Definition) -> bool {
    if def.test {
        return true;
    }
    let q = def.qualified.as_str();
    q == "tests"
        || q == "test"
        || q.starts_with("tests::")
        || q.starts_with("test::")
        || q.contains("::tests::")
        || q.contains("::test::")
        || q.ends_with("::tests")
        || q.ends_with("::test")
}

fn path_kind_rank(kind: Kind) -> u16 {
    match kind {
        Kind::Route => 0,
        Kind::Data => 1,
        Kind::Call | Kind::Method => 2,
        Kind::Reference => 4,
        Kind::Import => 6,
    }
}

fn path_endpoint_rank(def: &Definition) -> u8 {
    match def.kind.as_str() {
        "function" | "method" | "constructor" => 0,
        "struct" | "enum" | "trait" | "trait alias" | "union" | "type" | "macro" => 1,
        "constant" | "static" => 2,
        "module" => 3,
        _ => 4,
    }
}

struct PathEndpoint {
    /// Label printed in `(in ...)` when an endpoint resolves through an expanded
    /// member (e.g. `module crate::gate` or `trait crate::Scanner`).
    expanded_label: Option<String>,
    /// True when expanded from a file-backed Rust module (uses module member ranking).
    expanded_module: bool,
    /// Candidate `(definition_id, is_test_member, is_expanded_member)` endpoints.
    members: Vec<(usize, bool, bool)>,
}

fn expand_path_endpoint(index: &Index, id: usize) -> PathEndpoint {
    if let Some(info) = index.rust_module_info(id, |_| true)
        && !info.members.is_empty()
    {
        let qualified = index.definitions[id].qualified.clone();
        let module_prefix = format!("{qualified}::");
        let mut ids = info.members;
        ids.sort_unstable();
        ids.dedup();
        let members = ids
            .into_iter()
            .map(|mid| {
                let is_test = is_test_module_member(&index.definitions[mid], &module_prefix);
                (mid, is_test, false)
            })
            .collect();
        return PathEndpoint {
            expanded_label: Some(format!("module {qualified}")),
            expanded_module: true,
            members,
        };
    }
    if index.definitions[id].kind == "trait" && index.definitions[id].location.file.ends_with(".rs")
    {
        let methods = rust_trait_methods(index, id);
        if !methods.is_empty() {
            let qualified = index.definitions[id].qualified.clone();
            let mut members = Vec::with_capacity(methods.len() + 1);
            members.push((id, false, false));
            for mid in methods {
                members.push((mid, index.definitions[mid].test, true));
            }
            return PathEndpoint {
                expanded_label: Some(format!("trait {qualified}")),
                expanded_module: false,
                members,
            };
        }
    }
    PathEndpoint {
        expanded_label: None,
        expanded_module: false,
        members: vec![(id, false, false)],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct PathCost {
    mega_hubs: u16,
    test_nodes: u16,
    inferred: u16,
    effective_hops: u16,
    generic_hubs: u16,
    file_hops: u16,
    dir_tier: u8,
    hops: u16,
    exact_mismatch: u8,
    trait_dispatches: u16,
    kind_score: u32,
    degree_sum: u32,
    endpoint_rank: u8,
}

const DIR_START: usize = 0;
const DIR_FORWARD: usize = 1;
const DIR_BACKWARD: usize = 2;
const DIR_MIXED: usize = 3;

struct SemanticPath<'a> {
    start: usize,
    hops: Vec<(&'a Edge, bool)>,
}

/// Finds the highest-signal shortest relationship path between `from_ep` and
/// `to_ep` (`hops >= 1`). Avoids ultra-high-degree mega-hub intermediates,
/// test shortcuts, inferred (`possible`) links, and generic hubs whenever a
/// cleaner semantic path exists, while gracefully falling back when only a
/// mega-hub or test/inferred path connects the endpoints.
fn find_semantic_path<'a>(
    index: &'a Index,
    from_ep: &PathEndpoint,
    to_ep: &PathEndpoint,
) -> Option<SemanticPath<'a>> {
    let node_count = index.definitions.len();
    if node_count == 0 || from_ep.members.is_empty() || to_ep.members.is_empty() {
        return None;
    }

    let mut in_deg = Vec::with_capacity(node_count);
    let mut mega_hub = Vec::with_capacity(node_count);
    let mut generic_hub = Vec::with_capacity(node_count);
    let mut is_test = Vec::with_capacity(node_count);
    for (id, def) in index.definitions.iter().enumerate() {
        let deg = index.incoming(id).count();
        in_deg.push(deg.min(u32::MAX as usize) as u32);
        let is_mega = deg > PATH_MEGA_HUB_IN_DEGREE
            || (node_count >= 40 && deg >= 16 && deg.saturating_mul(5) >= node_count);
        mega_hub.push(is_mega);
        let short = crate::map::name(def);
        let tail = short.rsplit("::").next().unwrap_or(short);
        let is_generic = is_mega
            || deg > PATH_SOFT_HUB_IN_DEGREE
            || (deg >= 4 && PATH_GENERIC_BRIDGE_NAMES.contains(&tail));
        generic_hub.push(is_generic);
        is_test.push(is_test_definition(def));
    }

    let from_expanded = from_ep.expanded_module;
    let to_expanded = to_ep.expanded_module;

    let mut to_target = vec![None::<(bool, bool)>; node_count];
    for &(id, test_member, expanded_member) in &to_ep.members {
        to_target[id] = Some((test_member, expanded_member));
    }

    let num_states = node_count * 4;
    let goal_sentinel = num_states;
    let mut best = vec![None::<PathCost>; num_states];
    let mut prev = vec![None::<(usize, &'a Edge, bool)>; num_states];
    let mut heap = BinaryHeap::<Reverse<(PathCost, usize)>>::with_capacity(64);
    let mut neighbors_buf = Vec::<(usize, &'a Edge, bool)>::with_capacity(32);
    let mut best_goal: Option<(PathCost, usize)> = None;

    for &(seed_id, test_member, expanded_member) in &from_ep.members {
        let state = seed_id * 4 + DIR_START;
        let cost = PathCost {
            test_nodes: u16::from(from_expanded && test_member),
            exact_mismatch: u8::from(expanded_member),
            endpoint_rank: if from_expanded {
                path_endpoint_rank(&index.definitions[seed_id])
            } else {
                0
            },
            ..PathCost::default()
        };
        if best[state].is_none_or(|b| cost < b) {
            best[state] = Some(cost);
            heap.push(Reverse((cost, state)));
        }
    }

    while let Some(Reverse((cost, state))) = heap.pop() {
        if state == goal_sentinel {
            let Some((goal_cost, end_state)) = best_goal else {
                continue;
            };
            if cost > goal_cost {
                continue;
            }
            let mut route = Vec::new();
            let mut curr_state = end_state;
            while let Some((parent_state, edge, reverse)) = prev[curr_state] {
                route.push((edge, reverse));
                curr_state = parent_state;
            }
            route.reverse();
            return Some(SemanticPath {
                start: curr_state / 4,
                hops: route,
            });
        }

        if best[state].is_some_and(|b| b < cost) {
            continue;
        }
        if best_goal.is_some_and(|(goal_cost, _)| cost > goal_cost) {
            continue;
        }

        let node = state / 4;
        let dir = state % 4;
        if dir != DIR_START
            && let Some((test_target, expanded_target)) = to_target[node]
        {
            let mut goal_cost = cost;
            goal_cost.exact_mismatch = goal_cost
                .exact_mismatch
                .saturating_add(u8::from(expanded_target));
            if to_expanded {
                if test_target {
                    goal_cost.test_nodes = goal_cost.test_nodes.saturating_add(1);
                }
                goal_cost.endpoint_rank = goal_cost
                    .endpoint_rank
                    .saturating_add(path_endpoint_rank(&index.definitions[node]));
            }
            if best_goal.is_none_or(|(bc, _)| goal_cost < bc) {
                best_goal = Some((goal_cost, state));
                heap.push(Reverse((goal_cost, goal_sentinel)));
            }
            continue;
        }

        let (inter_mega, inter_test, inter_generic, inter_file, inter_deg) = if dir == DIR_START {
            (0u16, 0u16, 0u16, 0u16, 0u32)
        } else {
            (
                u16::from(mega_hub[node]),
                u16::from(is_test[node]),
                u16::from(generic_hub[node]),
                u16::from(index.definitions[node].kind == "file"),
                in_deg[node].min(255),
            )
        };

        neighbors_buf.clear();
        neighbors_buf.extend(
            index
                .outgoing(node)
                .filter(|edge| edge.to != node)
                .map(|edge| (edge.to, edge, false))
                .chain(index.incoming(node).filter_map(|edge| {
                    let from = edge.from?;
                    (from != node).then_some((from, edge, true))
                })),
        );
        neighbors_buf.sort_by(|&(target_a, edge_a, rev_a), &(target_b, edge_b, rev_b)| {
            let inf_a = edge_a.inferred && !is_trait_dispatch_edge(index, edge_a);
            let inf_b = edge_b.inferred && !is_trait_dispatch_edge(index, edge_b);
            (
                inf_a,
                edge_a.inferred,
                path_kind_rank(edge_a.kind),
                &edge_a.location,
                rev_a,
                target_a,
            )
                .cmp(&(
                    inf_b,
                    edge_b.inferred,
                    path_kind_rank(edge_b.kind),
                    &edge_b.location,
                    rev_b,
                    target_b,
                ))
        });

        for &(target, edge, reverse) in &neighbors_buf {
            let (next_dir, next_dir_tier, dir_delta) = match (dir, reverse) {
                (DIR_START, false) => (DIR_FORWARD, 0u8, 0u16),
                (DIR_START, true) => (DIR_BACKWARD, 1u8, 1u16),
                (DIR_FORWARD, false) => (DIR_FORWARD, 0u8, 0u16),
                (DIR_FORWARD, true) => (DIR_MIXED, 2u8, 2u16),
                (DIR_BACKWARD, true) => (DIR_BACKWARD, 1u8, 0u16),
                (DIR_BACKWARD, false) => (DIR_MIXED, 2u8, 1u16),
                (DIR_MIXED, _) => (DIR_MIXED, 2u8, 0u16),
                _ => unreachable!(),
            };
            let dispatch = is_trait_dispatch_edge(index, edge);
            let next_cost = PathCost {
                mega_hubs: cost.mega_hubs.saturating_add(inter_mega),
                test_nodes: cost.test_nodes.saturating_add(inter_test),
                inferred: cost
                    .inferred
                    .saturating_add(u16::from(edge.inferred && !dispatch)),
                effective_hops: cost
                    .effective_hops
                    .saturating_add(1)
                    .saturating_add(dir_delta)
                    .saturating_add(inter_generic.saturating_mul(2))
                    .saturating_add(inter_file.saturating_mul(2)),
                generic_hubs: cost.generic_hubs.saturating_add(inter_generic),
                file_hops: cost.file_hops.saturating_add(inter_file),
                dir_tier: next_dir_tier,
                hops: cost.hops.saturating_add(1),
                exact_mismatch: cost.exact_mismatch,
                trait_dispatches: cost.trait_dispatches.saturating_add(u16::from(dispatch)),
                kind_score: cost
                    .kind_score
                    .saturating_add(u32::from(path_kind_rank(edge.kind))),
                degree_sum: cost.degree_sum.saturating_add(inter_deg),
                endpoint_rank: cost.endpoint_rank,
            };
            if best_goal.is_some_and(|(goal_cost, _)| next_cost >= goal_cost) {
                continue;
            }
            let next_state = target * 4 + next_dir;
            if best[next_state].is_none_or(|b| next_cost < b) {
                best[next_state] = Some(next_cost);
                prev[next_state] = Some((state, edge, reverse));
                heap.push(Reverse((next_cost, next_state)));
            }
        }
    }

    None
}

fn path_report_with_files(
    index: &Index,
    from: &str,
    to: &str,
    cap: usize,
) -> Result<(Report, BTreeSet<String>)> {
    let from_id = index.select(from)?;
    let to_id = index.select(to)?;
    if from_id == to_id {
        let mut report = Report::new(cap);
        let mut files = BTreeSet::new();
        files.insert(index.definitions[from_id].location.file.clone());
        report.line(describe(&index.definitions[from_id]));
        return Ok((report, files));
    }

    let mut from_ep = expand_path_endpoint(index, from_id);
    let mut to_ep = expand_path_endpoint(index, to_id);
    let from_ids: HashSet<usize> = from_ep.members.iter().map(|&(id, _, _)| id).collect();
    let to_ids: HashSet<usize> = to_ep.members.iter().map(|&(id, _, _)| id).collect();
    if from_ep.expanded_label.is_some() {
        let disjoint: Vec<(usize, bool, bool)> = from_ep
            .members
            .iter()
            .copied()
            .filter(|(id, _, _)| !to_ids.contains(id))
            .collect();
        if !disjoint.is_empty() {
            from_ep.members = disjoint;
        }
    }
    if to_ep.expanded_label.is_some() {
        let disjoint: Vec<(usize, bool, bool)> = to_ep
            .members
            .iter()
            .copied()
            .filter(|(id, _, _)| !from_ids.contains(id))
            .collect();
        if !disjoint.is_empty() {
            to_ep.members = disjoint;
        }
    }

    let SemanticPath {
        start: resolved_from,
        hops,
    } = find_semantic_path(index, &from_ep, &to_ep)
        .context("no indexed relationship path found")?;

    let mut hop_paths = Vec::with_capacity(hops.len() * 2);
    for &(edge, reverse) in &hops {
        let other = if reverse { edge.from.unwrap() } else { edge.to };
        hop_paths.push(edge.location.file.as_str());
        hop_paths.push(index.definitions[other].location.file.as_str());
    }
    let base = hoistable_dir_prefix(&hop_paths, "  base: ");
    let mut report = Report::new(cap);
    let mut files = BTreeSet::new();
    files.insert(index.definitions[resolved_from].location.file.clone());
    let start_line = match &from_ep.expanded_label {
        Some(label) if resolved_from != from_id => {
            format!(
                "{} (in {label})",
                describe(&index.definitions[resolved_from])
            )
        }
        _ => describe(&index.definitions[resolved_from]),
    };
    report.line(start_line);
    if let Some(prefix) = &base {
        report.line(format!("  base: {prefix}"));
    }
    let hop_count = hops.len();
    for (idx, (edge, reverse)) in hops.into_iter().enumerate() {
        let direction = if reverse { "←" } else { "→" };
        let other = if reverse { edge.from.unwrap() } else { edge.to };
        let confidence = if edge.inferred { "possible " } else { "" };
        let end_suffix = if idx + 1 == hop_count
            && other != to_id
            && let Some(label) = &to_ep.expanded_label
        {
            format!(" (in {label})")
        } else {
            String::new()
        };
        files.insert(edge.location.file.clone());
        files.insert(index.definitions[other].location.file.clone());
        report.line(format!(
            "  {direction} {confidence}{} at {} → {}{end_suffix}",
            edge_relationship(index, edge),
            format_location_with_base(&edge.location, base.as_deref()),
            describe_with_base(&index.definitions[other], base.as_deref())
        ));
        if report.clipped {
            break;
        }
    }
    Ok((report, files))
}

pub fn code(workspace: &Workspace, file: &str, from: usize, to: usize, cap: usize) -> Result<()> {
    code_with_indent(workspace, file, from, to, cap, MIN_TRIM_INDENT)
}

fn code_with_indent(
    workspace: &Workspace,
    file: &str,
    from: usize,
    to: usize,
    cap: usize,
    min_indent: usize,
) -> Result<()> {
    let mut cache = SourceCache::default();
    code_with_indent_cached(workspace, &mut cache, file, from, to, cap, min_indent)?.finish()
}

fn code_with_indent_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    file: &str,
    from: usize,
    to: usize,
    cap: usize,
    min_indent: usize,
) -> Result<Report> {
    ensure!(
        from > 0 && from <= to,
        "expected a positive, ordered line range"
    );
    let lines = ensure_line_cached(workspace, cache, file, from)?;
    let shown = to.min(lines);
    let mut report = Report::new(cap);
    report.line(format!("{}:{from}-{shown}", display_path(file)));
    snippets_trimmed_cached(
        workspace,
        cache,
        file,
        &[(from, shown)],
        min_indent,
        &mut report,
    )?;
    if shown < to && !report.clipped {
        report.line(format!("  (file ends at line {lines})"));
    }
    Ok(report)
}

/// Minimum shared leading indentation width (in columns: `' '` = 1, `'\t'` = 4)
/// trimmed from displayed code snippets in `context` / `code` reports.
const MIN_TRIM_INDENT: usize = 4;
/// Minimum shared leading indentation width for plain `context --at`/`--symbol`
/// views that pair with `seen::Memory::show` (preserves parity on 1-level 4-space
/// function bodies while still trimming deeply nested blocks).
const SESSION_MIN_TRIM_INDENT: usize = 8;

/// Leading ASCII indentation slice (`' '` and `'\t'`) of `line`.
fn leading_indent(line: &str) -> &str {
    let end = line
        .bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    &line[..end]
}

/// Visual column width of an ASCII indentation slice (`' '` = 1, `'\t'` = 4).
fn indent_width(ws: &str) -> usize {
    ws.bytes()
        .map(|byte| if byte == b'\t' { 4 } else { 1 })
        .sum()
}

/// Longest common leading ASCII indentation byte length across all non-empty
/// lines when its visual width is at least `min_width`, or `0`.
fn shared_indent_strip(lines: &[&str], min_width: usize) -> usize {
    let mut shared: Option<&[u8]> = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let ws = leading_indent(line).as_bytes();
        shared = Some(match shared {
            None => ws,
            Some(current) => {
                let common = current
                    .iter()
                    .zip(ws)
                    .take_while(|(left, right)| left == right)
                    .count();
                &current[..common]
            }
        });
    }
    let Some(prefix) = shared else {
        return 0;
    };
    let prefix_str = std::str::from_utf8(prefix).unwrap_or("");
    if indent_width(prefix_str) >= min_width {
        prefix.len()
    } else {
        0
    }
}

fn strip_leading_indent(line: &str, strip: usize) -> &str {
    if strip == 0 {
        return line;
    }
    let drop = strip.min(leading_indent(line).len());
    &line[drop..]
}

/// Lines in a workspace file. A range that starts past the end is an error,
/// so a stale line number never looks like an empty location.
fn ensure_line_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    file: &str,
    line: usize,
) -> Result<usize> {
    let lines = cache.get_or_read(workspace, file)?.line_count();
    ensure!(
        line <= lines,
        "{} has {lines} lines; line {line} is past the end",
        display_path(file)
    );
    Ok(lines)
}

#[cfg(test)]
fn snippets_trimmed(
    workspace: &Workspace,
    file: &str,
    windows: &[(usize, usize)],
    min_indent: usize,
    report: &mut Report,
) -> Result<()> {
    let mut cache = SourceCache::default();
    snippets_trimmed_cached(workspace, &mut cache, file, windows, min_indent, report)
}

fn snippet_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    file: &str,
    from: usize,
    to: usize,
    report: &mut Report,
) -> Result<()> {
    snippets_trimmed_cached(
        workspace,
        cache,
        file,
        &[(from, to)],
        MIN_TRIM_INDENT,
        report,
    )
}

fn snippets_trimmed_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    file: &str,
    windows: &[(usize, usize)],
    min_indent: usize,
    report: &mut Report,
) -> Result<()> {
    if windows.is_empty() {
        return Ok(());
    }
    let source = cache.get_or_read(workspace, file)?;
    let digest = source.digest().to_owned();
    let total_lines = source.line_count();
    for (index, &(from, to)) in windows.iter().enumerate() {
        if report.clipped {
            break;
        }
        if index > 0 {
            report.line("  …");
            if report.clipped {
                break;
            }
        }
        let before = report.left();
        let mut last = None;
        let first = from.max(1);
        let end = to.min(total_lines);
        let count = end.saturating_sub(first) + usize::from(first <= end);
        let mut window_lines: Vec<(usize, &str)> = Vec::with_capacity(count);
        let mut raw: Vec<&str> = Vec::with_capacity(count);
        if first <= end {
            for line_no in first..=end {
                if let Some(content) = source.line(line_no) {
                    window_lines.push((line_no, content));
                    raw.push(content);
                }
            }
        }
        let strip = shared_indent_strip(&raw, min_indent);
        for (line_no, content) in window_lines {
            if report.clipped {
                break;
            }
            let shown = strip_leading_indent(content, strip);
            report.line(format!("  {line_no} | {shown}"));
            last = Some(line_no);
        }
        if let Some(last) = last {
            let printed = before.saturating_sub(report.left()) as u64;
            justless_state::history::saw_expand(
                workspace,
                file,
                from,
                last,
                digest.clone(),
                printed,
            );
        }
    }
    Ok(())
}

pub fn at(
    workspace: &Workspace,
    index: &Index,
    input: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<()> {
    let mut cache = SourceCache::default();
    let mut referenced = BTreeSet::new();
    let text = at_report_cached_with_files(
        workspace,
        &mut cache,
        index,
        input,
        cap,
        memory,
        &mut referenced,
    )?
    .into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    justless_state::history::record_graph_files(
        workspace,
        "context",
        text.len() as u64,
        referenced.iter().map(String::as_str),
    );
    Ok(())
}

#[cfg(test)]
fn at_report_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    input: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<Report> {
    let mut referenced = BTreeSet::new();
    at_report_cached_with_files(workspace, cache, index, input, cap, memory, &mut referenced)
}

fn at_report_cached_with_files(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    input: &str,
    cap: usize,
    memory: Option<&mut Memory>,
    referenced: &mut BTreeSet<String>,
) -> Result<Report> {
    let (file, range) = input
        .rsplit_once(':')
        .context("use a workspace-relative path and line, e.g. src/lib.rs:10")?;
    let (start, end) = range.split_once('-').unwrap_or((range, range));
    let start = start.parse::<usize>().context("invalid source line")?;
    let end = end.parse::<usize>().context("invalid source line")?;
    ensure!(
        start > 0 && start <= end,
        "expected a positive, ordered line range"
    );
    let lines = ensure_line_cached(workspace, cache, file, start)?;
    let mut report = Report::new(cap);
    at_location_cached(
        workspace,
        cache,
        index,
        &Location {
            file: file.to_owned(),
            start,
            end: end.min(lines),
        },
        None,
        &mut report,
        memory,
        referenced,
    )?;
    Ok(report)
}

/// The symbol's source. In a session, a symbol read before prints only the
/// lines that changed since, or one line when none did.
pub fn symbol(
    workspace: &Workspace,
    index: &Index,
    name: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<()> {
    let id = index.select(name)?;
    let definition = &index.definitions[id];
    let location = &definition.location;
    let mut cache = SourceCache::default();
    let report = match memory {
        None => code_with_indent_cached(
            workspace,
            &mut cache,
            &location.file,
            location.start,
            location.end,
            cap,
            SESSION_MIN_TRIM_INDENT,
        )?,
        Some(memory) => {
            let line_count = cache.get_or_read(workspace, &location.file)?.line_count();
            if location.start == 0 || location.start > line_count {
                code_with_indent_cached(
                    workspace,
                    &mut cache,
                    &location.file,
                    location.start,
                    location.end,
                    cap,
                    SESSION_MIN_TRIM_INDENT,
                )?
            } else {
                let text = &cache.get_or_read(workspace, &location.file)?.text;
                let mut report = Report::new(cap);
                memory.show(
                    workspace,
                    text,
                    &Symbol {
                        file: &location.file,
                        name: &seen_name(index, id),
                        start: location.start,
                        end: location.end,
                    },
                    &overlapping_names(index, id),
                    (location.start, location.end),
                    true,
                    &mut report,
                );
                report
            }
        }
    };
    let text = report.into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    justless_state::history::record_graph_files(
        workspace,
        "context",
        text.len() as u64,
        [location.file.as_str()],
    );
    Ok(())
}

/// The name a session remembers a definition by: its qualified name, numbered
/// from the second definition of that name in the same file, such as a
/// cfg-gated twin, so one twin's view is never compared with another's.
fn seen_name(index: &Index, id: usize) -> String {
    let definition = &index.definitions[id];
    let earlier = if definition.location.start <= 1 {
        0
    } else {
        let before = Location {
            file: definition.location.file.clone(),
            start: 1,
            end: definition.location.start - 1,
        };
        index
            .at(&before)
            .into_iter()
            .filter(|&other_id| {
                let other = &index.definitions[other_id];
                other.qualified == definition.qualified
                    && other.location.start < definition.location.start
            })
            .count()
    };
    if earlier == 0 {
        definition.qualified.clone()
    } else {
        format!("{}#{}", definition.qualified, earlier + 1)
    }
}

/// The names a session remembers the definitions of `file` by that share any
/// of lines `from..=to`, such as a method and the block around it.
pub fn seen_names(index: &Index, file: &str, from: usize, to: usize) -> Vec<String> {
    let all_in_file = index.at(&Location {
        file: file.to_owned(),
        start: 1,
        end: usize::MAX,
    });
    if all_in_file.is_empty() {
        return Vec::new();
    }
    let mut starts_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut overlapping: Vec<usize> = Vec::new();
    for &id in &all_in_file {
        let def = &index.definitions[id];
        starts_by_name
            .entry(def.qualified.as_str())
            .or_default()
            .push(def.location.start);
        if def.location.start <= to && from <= def.location.end {
            overlapping.push(id);
        }
    }
    overlapping.sort_unstable();
    overlapping
        .into_iter()
        .map(|id| {
            let def = &index.definitions[id];
            let earlier = starts_by_name
                .get(def.qualified.as_str())
                .map_or(0, |starts| {
                    starts.iter().filter(|&&s| s < def.location.start).count()
                });
            if earlier == 0 {
                def.qualified.clone()
            } else {
                format!("{}#{}", def.qualified, earlier + 1)
            }
        })
        .collect()
}

/// The other definitions that share lines with definition `id`.
fn overlapping_names(index: &Index, id: usize) -> Vec<String> {
    let location = &index.definitions[id].location;
    let own = seen_name(index, id);
    let mut names = seen_names(index, &location.file, location.start, location.end);
    names.retain(|name| *name != own);
    names
}

/// Distinct log lines listed for one source location in `context --run`.
const MAX_DIAGNOSTICS_PER_LOCATION: usize = 4;

enum Resolution {
    /// One enclosing symbol: the innermost non-file/non-module member containing
    /// the location, or the first file/module definition when no members overlap.
    Single {
        best: usize,
        overlapping: Vec<usize>,
    },
    /// A range spanning multiple non-file/non-module symbols.
    Multiple { members: Vec<usize> },
    /// No indexed symbol overlaps the location.
    None,
}

fn resolve_location(index: &Index, location: &Location) -> Resolution {
    let definitions = index.at(location);
    let members: Vec<usize> = definitions
        .iter()
        .copied()
        .filter(|&id| !matches!(index.definitions[id].kind.as_str(), "file" | "module"))
        .collect();
    if let Some(best) = members.iter().copied().find(|&id| {
        let span = &index.definitions[id].location;
        span.start <= location.start && location.end <= span.end
    }) {
        return Resolution::Single {
            best,
            overlapping: members,
        };
    }
    if !members.is_empty() {
        return Resolution::Multiple { members };
    }
    match definitions.first().copied() {
        Some(best) => Resolution::Single {
            best,
            overlapping: definitions,
        },
        None => Resolution::None,
    }
}

fn snippet_window(definition: &Definition, location: &Location) -> (usize, usize) {
    let from = location
        .start
        .saturating_sub(3)
        .max(definition.location.start);
    let to = location
        .end
        .max(location.start.saturating_add(3))
        .min(definition.location.end)
        .min(from.saturating_add(14));
    (from, to.max(from))
}

fn merge_windows(mut windows: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    windows.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (from, to) in windows {
        match merged.last_mut() {
            Some((_, last_to)) if from <= last_to.saturating_add(1) => {
                *last_to = (*last_to).max(to);
            }
            _ => merged.push((from, to)),
        }
    }
    merged
}

fn emit_diagnostics(
    directory: &std::path::Path,
    justless: &str,
    id: &str,
    location: &Location,
    diagnostics: &[&capture::Diagnostic],
    base: Option<&str>,
    report: &mut Report,
) -> Result<()> {
    let shown = diagnostics.len().min(MAX_DIAGNOSTICS_PER_LOCATION);
    let display_loc = format_location_with_base(location, base);
    for diagnostic in &diagnostics[..shown] {
        if report.clipped {
            break;
        }
        report.line(format!(
            "{display_loc} · log {}:{}",
            diagnostic.stream.name(),
            diagnostic.log_line
        ));
        report.line(format!(
            "  Replay: {justless} log {id} --stream {} --from {} --to {}",
            diagnostic.stream.name(),
            diagnostic.log_line.saturating_sub(2).max(1),
            diagnostic.log_line.saturating_add(2)
        ));
        for line in capture::diagnostic_excerpt(directory, diagnostic)? {
            report.line(line);
        }
    }
    if diagnostics.len() > shown && !report.clipped {
        report.line(format!(
            "  +{} more log line(s) at this location. {justless} search {id} {}",
            diagnostics.len() - shown,
            justless_core::workspace::shell_text(&location.file)
        ));
    }
    Ok(())
}

pub fn from_run(workspace: &Workspace, index: &Index, id: &str, cap: usize) -> Result<()> {
    let (directory, text, source, referenced) = from_run_report(workspace, index, id, cap)?;
    io::stdout().lock().write_all(text.as_bytes())?;
    // The log lines and notes retrieve the run's output again. The source shown
    // beside them does not.
    justless_state::history::recall(
        &directory,
        justless_state::history::Retrieval::Context,
        Some(text.len().saturating_sub(source) as u64),
    );
    justless_state::history::record_graph_files(
        workspace,
        "context",
        text.len() as u64,
        referenced.iter().map(String::as_str),
    );
    Ok(())
}

fn from_run_report(
    workspace: &Workspace,
    index: &Index,
    id: &str,
    cap: usize,
) -> Result<(std::path::PathBuf, String, usize, BTreeSet<String>)> {
    let (directory, run) = capture::load(workspace, id)?;
    let mut report = Report::new(cap);
    let mut cache = SourceCache::default();
    let mut referenced = BTreeSet::new();
    let justless = workspace.justless();
    // Bytes of source shown around the locations.
    let mut source = 0;
    report.line(format!(
        "Run {id} · {} source locations",
        run.diagnostics.len()
    ));
    if run.diagnostics.is_empty() {
        report.line(format!("No indexed source location found. Inspect {justless} search {id} <text> or {justless} log {id}."));
    }
    // Group by source location in O(D) while keeping every distinct log line:
    // progress output and the real error often name the same line, and the
    // error must survive.
    let mut groups: Vec<(&Location, Vec<&capture::Diagnostic>)> =
        Vec::with_capacity(run.diagnostics.len());
    let mut by_loc: HashMap<(&str, usize, usize), usize> =
        HashMap::with_capacity(run.diagnostics.len());
    let mut seen_diag: HashSet<(usize, &str, usize)> =
        HashSet::with_capacity(run.diagnostics.len());
    for diagnostic in &run.diagnostics {
        let location = &diagnostic.location;
        let loc_key = (location.file.as_str(), location.start, location.end);
        let slot = *by_loc.entry(loc_key).or_insert_with(|| {
            let pos = groups.len();
            groups.push((location, Vec::new()));
            pos
        });
        if seen_diag.insert((slot, diagnostic.stream.name(), diagnostic.log_line)) {
            groups[slot].1.push(diagnostic);
        }
    }
    // A failed command usually reports its error on stderr; list those first, both
    // within a location and across locations, so a tight budget keeps them.
    let on_stderr = |d: &&capture::Diagnostic| d.stream.name() == "stderr";
    if run.status != 0 {
        for (_, list) in &mut groups {
            list.sort_by_key(|d| !on_stderr(d));
        }
        groups.sort_by_key(|(_, list)| !list.iter().any(on_stderr));
    }
    // Group non-stale locations sharing one enclosing symbol so the symbol's
    // metadata prints once and overlapping ±3-line snippets merge cleanly.
    enum RunEntry<'a> {
        Symbol {
            best: usize,
            overlapping: Vec<usize>,
            overlapping_seen: HashSet<usize>,
            items: Vec<(&'a Location, Vec<&'a capture::Diagnostic>)>,
        },
        Standalone {
            location: &'a Location,
            diagnostics: Vec<&'a capture::Diagnostic>,
            stale: bool,
        },
    }
    let mut entries: Vec<RunEntry<'_>> = Vec::with_capacity(groups.len());
    let mut by_symbol: HashMap<usize, usize> = HashMap::new();
    for (location, diagnostics) in groups {
        let stale = run
            .source_digests
            .get(&location.file)
            .is_some_and(|digest| index.files.get(&location.file) != Some(digest));
        if !stale
            && let Resolution::Single { best, overlapping } = resolve_location(index, location)
        {
            if let Some(&slot) = by_symbol.get(&best) {
                if let RunEntry::Symbol {
                    overlapping: existing,
                    overlapping_seen,
                    items,
                    ..
                } = &mut entries[slot]
                {
                    if location.end > location.start {
                        for id in overlapping {
                            if overlapping_seen.insert(id) {
                                existing.push(id);
                            }
                        }
                    }
                    items.push((location, diagnostics));
                }
            } else {
                let slot = entries.len();
                let keep_overlap = if location.end > location.start {
                    overlapping
                } else {
                    Vec::new()
                };
                let overlapping_seen: HashSet<usize> = keep_overlap.iter().copied().collect();
                entries.push(RunEntry::Symbol {
                    best,
                    overlapping: keep_overlap,
                    overlapping_seen,
                    items: vec![(location, diagnostics)],
                });
                by_symbol.insert(best, slot);
            }
        } else {
            entries.push(RunEntry::Standalone {
                location,
                diagnostics,
                stale,
            });
        }
    }
    let mut run_paths: Vec<&str> = Vec::new();
    for entry in &entries {
        match entry {
            RunEntry::Symbol { best, items, .. } => {
                for (loc, _) in items {
                    run_paths.push(loc.file.as_str());
                }
                run_paths.push(index.definitions[*best].location.file.as_str());
            }
            RunEntry::Standalone { location, .. } => {
                run_paths.push(location.file.as_str());
            }
        }
    }
    let base = hoistable_dir_prefix(&run_paths, "  base: ");
    if let Some(prefix) = &base {
        report.line(format!("  base: {prefix}"));
    }
    for entry in entries {
        if report.clipped {
            break;
        }
        match entry {
            RunEntry::Symbol {
                best,
                overlapping,
                items,
                ..
            } => {
                for (location, diagnostics) in &items {
                    emit_diagnostics(
                        &directory,
                        &justless,
                        id,
                        location,
                        diagnostics,
                        base.as_deref(),
                        &mut report,
                    )?;
                    if report.clipped {
                        break;
                    }
                }
                if !report.clipped {
                    let locations: Vec<&Location> = items.iter().map(|(loc, _)| *loc).collect();
                    let room = report.left();
                    detail_multi_cached(
                        workspace,
                        &mut cache,
                        index,
                        best,
                        &locations,
                        &overlapping,
                        base.as_deref(),
                        &mut report,
                        SnippetView::Report,
                        &mut referenced,
                    )?;
                    source += room.saturating_sub(report.left());
                }
            }
            RunEntry::Standalone {
                location,
                diagnostics,
                stale,
            } => {
                emit_diagnostics(
                    &directory,
                    &justless,
                    id,
                    location,
                    &diagnostics,
                    base.as_deref(),
                    &mut report,
                )?;
                if report.clipped {
                    break;
                }
                if stale {
                    referenced.insert(location.file.clone());
                    report.line("  Source changed or disappeared after this run. Re-run the command for current locations.");
                } else {
                    let room = report.left();
                    at_location_cached(
                        workspace,
                        &mut cache,
                        index,
                        location,
                        base.as_deref(),
                        &mut report,
                        None,
                        &mut referenced,
                    )?;
                    source += room.saturating_sub(report.left());
                }
            }
        }
    }
    Ok((directory, report.into_string(), source, referenced))
}

#[cfg(test)]
fn at_location(
    workspace: &Workspace,
    index: &Index,
    location: &Location,
    report: &mut Report,
    memory: Option<&mut Memory>,
) -> Result<()> {
    let mut cache = SourceCache::default();
    let mut referenced = BTreeSet::new();
    at_location_cached(
        workspace,
        &mut cache,
        index,
        location,
        None,
        report,
        memory,
        &mut referenced,
    )
}

#[allow(clippy::too_many_arguments)]
fn at_location_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    location: &Location,
    base: Option<&str>,
    report: &mut Report,
    mut memory: Option<&mut Memory>,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    referenced.insert(location.file.clone());
    match resolve_location(index, location) {
        Resolution::Single { best, overlapping } => detail_cached(
            workspace,
            cache,
            index,
            best,
            location,
            &overlapping,
            base,
            report,
            memory,
            referenced,
        ),
        Resolution::Multiple { members } => {
            // Find outermost spans in O(M log M) while keeping identical-span twins.
            let mut sorted = members.clone();
            sorted.sort_by_key(|&id| {
                let span = &index.definitions[id].location;
                (span.start, Reverse(span.end), id)
            });
            let mut outermost: Vec<usize> = Vec::with_capacity(sorted.len());
            let mut enclosing: Option<(usize, usize)> = None;
            for &id in &sorted {
                let span = &index.definitions[id].location;
                let pair = (span.start, span.end);
                if let Some((es, ee)) = enclosing
                    && (es, ee) != pair
                    && es <= pair.0
                    && pair.1 <= ee
                {
                    continue;
                }
                outermost.push(id);
                if enclosing.is_none_or(|(_, ee)| pair.1 > ee) {
                    enclosing = Some(pair);
                }
            }
            outermost.sort_by_key(|&id| (index.definitions[id].location.start, id));
            let mut names: Vec<_> = outermost
                .iter()
                .take(24)
                .map(|&id| {
                    let qualified = &index.definitions[id].qualified;
                    qualified.rsplit("::").next().unwrap_or(qualified)
                })
                .collect();
            let more = outermost.len().saturating_sub(names.len());
            let rest = format!("+{more} more");
            if more > 0 {
                names.push(&rest);
            }
            report.line(format!(
                "{} · {} symbols: {}",
                format_location_with_base(location, base),
                outermost.len(),
                names.join(", ")
            ));
            for id in outermost {
                if report.clipped {
                    break;
                }
                let span = &index.definitions[id].location;
                let part = Location {
                    file: location.file.clone(),
                    start: span.start.max(location.start),
                    end: span.end.min(location.end),
                };
                // Members such as a class's methods are named under their owner.
                let mut inner: Vec<usize> = members
                    .iter()
                    .copied()
                    .filter(|&other| {
                        let member = &index.definitions[other].location;
                        other != id && span.start <= member.start && member.end <= span.end
                    })
                    .collect();
                inner.sort_by_key(|&other| (index.definitions[other].location.start, other));
                detail_cached(
                    workspace,
                    cache,
                    index,
                    id,
                    &part,
                    &inner,
                    base,
                    report,
                    memory.as_deref_mut(),
                    referenced,
                )?;
            }
            Ok(())
        }
        Resolution::None => {
            report.line(format!(
                "{} · no enclosing indexed symbol",
                format_location_with_base(location, base)
            ));
            if let Some(error) = index.errors.get(&location.file) {
                report.line(format!("  Parse error: {error}"));
            }
            snippet_cached(
                workspace,
                cache,
                &location.file,
                location.start.saturating_sub(2).max(1),
                location.end.min(location.start.saturating_add(8)),
                report,
            )
        }
    }
}

enum SnippetView<'a> {
    /// `context --at` with an active session (`seen::Memory::show` renders deltas).
    Session(&'a mut Memory),
    /// `context --at` without a session: trims deep shared indent (`>= 8` cols)
    /// so single-level 4-space windows match `seen::Memory::show`.
    AtPlain,
    /// `context --run` and `context --changes`: trims shared indent (`>= 4` cols).
    Report,
}

/// One symbol around a location: its calls, related tests, the other symbols
/// the range overlaps, and source from the location.
#[allow(clippy::too_many_arguments)]
fn detail_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    best: usize,
    location: &Location,
    overlapping: &[usize],
    base: Option<&str>,
    report: &mut Report,
    memory: Option<&mut Memory>,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    let keep = if location.end > location.start {
        overlapping
    } else {
        &[]
    };
    let view = match memory {
        Some(mem) => SnippetView::Session(mem),
        None => SnippetView::AtPlain,
    };
    let locations = [location];
    detail_multi_cached(
        workspace, cache, index, best, &locations, keep, base, report, view, referenced,
    )
}

/// One symbol around one or more locations: prints its metadata once and merges
/// overlapping ±3-line source windows into disjoint sorted windows.
#[allow(clippy::too_many_arguments)]
fn detail_multi_cached(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    best: usize,
    locations: &[&Location],
    overlapping: &[usize],
    base: Option<&str>,
    report: &mut Report,
    view: SnippetView<'_>,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    let definition = &index.definitions[best];
    referenced.insert(definition.location.file.clone());
    report.line(describe_with_base(definition, base));
    // Sort outgoing call/bridge/import edges once by (inferred, nearest distance, line),
    // then group repeated call sites to the same target into one line so all line
    // numbers survive without duplicating the target summary.
    let mut ranked_edges: Vec<(bool, usize, usize, &Edge)> = index
        .outgoing(best)
        .filter(|edge| {
            is_call(edge.kind) || matches!(edge.kind, Kind::Route | Kind::Data | Kind::Import)
        })
        .map(|edge| {
            let distance = locations
                .iter()
                .map(|location| edge.location.start.abs_diff(location.start))
                .min()
                .unwrap_or(usize::MAX);
            (edge.inferred, distance, edge.location.start, edge)
        })
        .collect();
    ranked_edges.sort_by_key(|&(inferred, distance, start, _)| (inferred, distance, start));

    type DetailEdgeKey<'a> = (usize, Kind, bool, &'a str);
    let mut edge_groups: Vec<(DetailEdgeKey<'_>, BTreeSet<(usize, usize)>)> = Vec::new();
    let mut edge_by_target: HashMap<usize, usize> = HashMap::new();
    for (_, _, _, edge) in ranked_edges {
        if let Some(&slot) = edge_by_target.get(&edge.to) {
            let (key, spans) = &mut edge_groups[slot];
            if key.1 == edge.kind && key.2 == edge.inferred && key.3 == edge.location.file.as_str()
            {
                spans.insert((edge.location.start, edge.location.end));
            }
        } else if edge_groups.len() < 4 {
            let slot = edge_groups.len();
            let mut spans = BTreeSet::new();
            spans.insert((edge.location.start, edge.location.end));
            edge_groups.push((
                (
                    edge.to,
                    edge.kind,
                    edge.inferred,
                    edge.location.file.as_str(),
                ),
                spans,
            ));
            edge_by_target.insert(edge.to, slot);
        }
    }
    for ((to, kind, inferred, origin_file), spans) in edge_groups {
        let description = match kind {
            Kind::Call | Kind::Method => "calls",
            Kind::Import => "imports",
            Kind::Route => "HTTP route to",
            Kind::Data => "SQL relation to",
            Kind::Reference => "references",
        };
        let confidence = if inferred {
            "possible relationship · "
        } else {
            ""
        };
        let origin = if origin_file == definition.location.file {
            format_same_file_spans(&spans)
        } else {
            format_line_spans_with_base(origin_file, &spans, base)
        };
        referenced.insert(index.definitions[to].location.file.clone());
        referenced.insert(origin_file.to_owned());
        report.line(format!(
            "  {confidence}{description} {} (from {origin})",
            describe_with_base(&index.definitions[to], base),
        ));
    }
    if !definition.test {
        for (id, _, inferred) in index.related_tests(best, 3) {
            let confidence = if inferred {
                "possible related test"
            } else {
                "related test"
            };
            referenced.insert(index.definitions[id].location.file.clone());
            report.line(format!(
                "  {confidence}: {}",
                describe_with_base(&index.definitions[id], base)
            ));
        }
    }
    if !overlapping.is_empty() {
        let others: Vec<_> = overlapping
            .iter()
            .filter(|&&id| id != best && index.definitions[id].location != definition.location)
            .collect();
        for &&id in others.iter().take(4) {
            report.line(format!(
                "  overlaps {}",
                describe_with_base(&index.definitions[id], base)
            ));
        }
        if others.len() > 4 {
            report.line(format!(
                "  … and {} more overlapping symbols",
                others.len() - 4
            ));
        }
    }
    let windows = merge_windows(
        locations
            .iter()
            .map(|location| snippet_window(definition, location))
            .collect(),
    );
    let file = locations
        .first()
        .map_or(definition.location.file.as_str(), |loc| loc.file.as_str());
    match (view, windows.as_slice()) {
        (SnippetView::Session(memory), &[(from, to)]) => {
            let text = &cache.get_or_read(workspace, file)?.text;
            memory.show(
                workspace,
                text,
                &Symbol {
                    file,
                    name: &seen_name(index, best),
                    start: definition.location.start,
                    end: definition.location.end,
                },
                &overlapping_names(index, best),
                (from, to),
                false,
                report,
            );
        }
        (SnippetView::AtPlain | SnippetView::Session(_), _) => snippets_trimmed_cached(
            workspace,
            cache,
            file,
            &windows,
            SESSION_MIN_TRIM_INDENT,
            report,
        )?,
        (SnippetView::Report, _) => {
            snippets_trimmed_cached(workspace, cache, file, &windows, MIN_TRIM_INDENT, report)?
        }
    }
    if let Some(&(first_from, _)) = windows.first()
        && definition.declaration < first_from
        && !report.clipped
    {
        report.line(format!(
            "  Declaration starts at {}:{}",
            display_with_base(file, base),
            definition.declaration
        ));
    }
    Ok(())
}

/// What `--changes` compares the working tree with.
#[derive(Clone, Debug)]
pub enum Since {
    /// `HEAD`, untracked files included.
    Head,
    /// The index against `HEAD`.
    Staged,
    /// The merge base of a ref and `HEAD`: a branch's commits and the
    /// working tree on top of them, untracked files included.
    Base {
        name: String,
        commit: String,
        short: String,
    },
}

impl Since {
    /// Resolves `--staged` or `--base REF`. A ref that names no commit, or
    /// shares no history with `HEAD`, is an error rather than an empty diff.
    pub fn resolve(workspace: &Workspace, staged: bool, base: Option<&str>) -> Result<Since> {
        let Some(name) = base else {
            return Ok(if staged { Since::Staged } else { Since::Head });
        };
        // `--end-of-options` below keeps such a name from being read as an option.
        ensure!(
            !name.starts_with('-'),
            "--base {name}: a Git ref cannot start with '-'"
        );
        let inside = workspace.git(&["rev-parse", "--is-inside-work-tree"])?;
        ensure!(
            inside.status.success() && inside.stdout.starts_with(b"true"),
            "--base needs a Git repository: {}",
            first_line(&inside.stderr)
        );
        let target = workspace.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ])?;
        ensure!(
            target.status.success(),
            "--base {name}: no such commit in this repository"
        );
        let target = first_line(&target.stdout);
        let merge_base = workspace.git(&["merge-base", &target, "HEAD"])?;
        ensure!(
            merge_base.status.success(),
            "--base {name}: no common history with HEAD{}",
            if workspace
                .git(&["rev-parse", "--is-shallow-repository"])
                .is_ok_and(|output| output.stdout.starts_with(b"true"))
            {
                " in this shallow clone; fetch more history"
            } else {
                ""
            }
        );
        let commit = first_line(&merge_base.stdout);
        let short = workspace
            .git(&["rev-parse", "--short", &commit])
            .map(|output| first_line(&output.stdout))
            .unwrap_or_else(|_| commit.chars().take(7).collect());
        Ok(Since::Base {
            name: name.to_owned(),
            commit,
            short,
        })
    }

    /// The commit whose files are the version before the change.
    pub fn rev(&self) -> &str {
        match self {
            Since::Base { commit, .. } => commit,
            _ => "HEAD",
        }
    }

    /// What a clean comparison says, with how to review a branch's commits.
    pub fn nothing_changed(&self, workspace: &Workspace) -> String {
        match self {
            Since::Head => format!("No changed files. {}", base_hint(workspace, "review")),
            Since::Staged => "No changed files.".into(),
            Since::Base { name, short, .. } => {
                format!("No changed files against {name} (merge-base {short}).")
            }
        }
    }
}

/// How to `verb` a branch's commits when nothing changed against `HEAD`,
/// naming a ref to pass when one fits: never one that names no commit here.
pub fn base_hint(workspace: &Workspace, verb: &str) -> String {
    match suggested_base(workspace) {
        Some(name) => {
            format!("To {verb} a branch's commits, add --base REF, such as --base {name}.")
        }
        None => format!("To {verb} a branch's commits, add --base REF."),
    }
}

/// The remote's default branch, or a usual local one, that names a commit
/// other than `HEAD`.
fn suggested_base(workspace: &Workspace) -> Option<String> {
    let commit = |name: &str| {
        let output = workspace
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{name}^{{commit}}"),
            ])
            .ok()?;
        output.status.success().then(|| first_line(&output.stdout))
    };
    let head = commit("HEAD")?;
    let remote = workspace
        .git(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
        .ok()
        .filter(|output| output.status.success())
        .map(|output| first_line(&output.stdout))
        .filter(|name| !name.is_empty());
    remote
        .into_iter()
        .chain(["main", "master", "trunk", "develop"].map(str::to_owned))
        .find(|name| commit(name).is_some_and(|at| at != head))
}

pub enum Change {
    Unindexed,
    StagedDiffers,
    Empty,
    Ranges(Vec<(usize, usize)>),
    /// Lines removed without a replacement.
    Deleted(Vec<Deletion>),
    /// A change to the file as a whole that no line range shows, such as
    /// `mode 100755 -> 100644`, a binary body, a symlink target or a
    /// submodule commit. Nothing can trace what depends on it.
    FileLevel(String),
    /// Where an added file came from: `renamed from …` or `copied from …`.
    /// The change itself is still the deleted and the added path.
    Origin(String),
}

/// Lines a change removed from a file without adding any in their place.
pub struct Deletion {
    /// The current line the removed lines followed (0 for the top of the file).
    pub after: usize,
    /// The removed lines in the committed version, inclusive.
    pub old: (usize, usize),
    /// Symbols that lay entirely inside the removed lines, as (name, kind).
    pub symbols: Vec<(String, String)>,
    /// The text of the removed lines, as the diff showed them.
    pub lines: Vec<String>,
    /// The definitions removed with `symbols`, nested ones included, as the
    /// committed version declared them, each with the position in `symbols`
    /// of the outermost symbol that held it.
    pub removed: Vec<(usize, crate::index::Removed)>,
}

/// Name the symbols each deletion removed, from the committed version of `file`
/// at `rev`. Leaves the list empty when that version cannot be read or parsed.
fn deleted_symbols(workspace: &Workspace, file: &str, rev: &str, deletions: &mut [Deletion]) {
    let Ok(output) = workspace.git(&["show", &format!("{rev}:./{file}")]) else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return;
    };
    if let Some(idl_lang) = justless_syntax::idl_graph::IdlLanguage::detect(file, &text) {
        let facts = justless_syntax::idl_graph::parse(idl_lang, &text);
        let symbols: Vec<(String, String, usize, usize)> = facts
            .definitions
            .iter()
            .map(|tag| (tag.path.clone(), tag.kind.clone(), tag.start, tag.end))
            .collect();
        let mut spans = Vec::new();
        for deletion in deletions.iter_mut() {
            let (first, last) = deletion.old;
            let inside = |start: usize, end: usize| first <= start && end <= last;
            let mut outermost = Vec::new();
            for (name, kind, start, end) in &symbols {
                let nested = symbols.iter().any(|(_, _, s, e)| {
                    (s, e) != (start, end) && inside(*s, *e) && s <= start && end <= e
                });
                if inside(*start, *end) && !nested {
                    deletion.symbols.push((name.clone(), kind.clone()));
                    outermost.push((*start, *end));
                }
            }
            spans.push(outermost);
        }
        for tag in facts.definitions {
            let (start, end) = (tag.start, tag.end);
            let holder = deletions
                .iter_mut()
                .zip(&spans)
                .find_map(|(deletion, spans)| {
                    let (first, last) = deletion.old;
                    if start < first || last < end {
                        return None;
                    }
                    let owner = spans.iter().position(|&(s, e)| s <= start && end <= e)?;
                    Some((deletion, owner))
                });
            if let Some((deletion, owner)) = holder {
                deletion.removed.push((owner, Removed::Foreign(tag)));
            }
        }
        return;
    }
    let mut snapshot = justless_syntax::snapshot::Snapshot::from_text(file, text);
    if snapshot.index(file).is_err() {
        return;
    }
    let symbols = snapshot.symbols();
    let mut spans = Vec::new();
    for deletion in deletions.iter_mut() {
        let (first, last) = deletion.old;
        let inside = |start: usize, end: usize| first <= start && end <= last;
        let mut outermost = Vec::new();
        for (name, kind, start, end) in &symbols {
            // Keep the outermost removed symbol; its members went with it.
            let nested = symbols.iter().any(|(_, _, s, e)| {
                (s, e) != (start, end) && inside(*s, *e) && s <= start && end <= e
            });
            if inside(*start, *end) && !nested {
                deletion.symbols.push((name.clone(), kind.clone()));
                outermost.push((*start, *end));
            }
        }
        spans.push(outermost);
    }
    // The same definitions as the index parses them, to restore while resolving
    // the references that remain.
    let removed: Vec<(usize, usize, Removed)> = if file.ends_with(".rs") {
        justless_syntax::rust_syntax::parse(&snapshot.text)
            .map(|syntax| {
                syntax
                    .symbols
                    .into_iter()
                    .map(|symbol| (symbol.start, symbol.end, Removed::Rust(symbol)))
                    .collect()
            })
            .unwrap_or_default()
    } else if let Some(grammar) = justless_syntax::polyglot::Grammar::detect(file, &snapshot.text) {
        justless_syntax::polyglot::Parsers::default()
            .parse(grammar, &snapshot.text)
            .map(|facts| {
                facts
                    .definitions
                    .into_iter()
                    .map(|tag| (tag.start, tag.end, Removed::Foreign(tag)))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    for (start, end, definition) in removed {
        let holder = deletions
            .iter_mut()
            .zip(&spans)
            .find_map(|(deletion, spans)| {
                let (first, last) = deletion.old;
                if start < first || last < end {
                    return None;
                }
                let owner = spans.iter().position(|&(s, e)| s <= start && end <= e)?;
                Some((deletion, owner))
            });
        if let Some((deletion, owner)) = holder {
            deletion.removed.push((owner, definition));
        }
    }
}

pub fn changed(workspace: &Workspace, index: &Index, since: &Since, cap: usize) -> Result<()> {
    let mut cache = SourceCache::default();
    let mut referenced = BTreeSet::new();
    let text = changed_report_cached_with_files(
        workspace,
        &mut cache,
        index,
        since,
        cap,
        &mut referenced,
    )?
    .into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    justless_state::history::record_graph_files(
        workspace,
        "context",
        text.len() as u64,
        referenced.iter().map(String::as_str),
    );
    Ok(())
}

#[cfg(test)]
fn changed_report(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    cap: usize,
) -> Result<Report> {
    let mut cache = SourceCache::default();
    let mut referenced = BTreeSet::new();
    changed_report_cached_with_files(workspace, &mut cache, index, since, cap, &mut referenced)
}

fn changed_report_cached_with_files(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    since: &Since,
    cap: usize,
    referenced: &mut BTreeSet<String>,
) -> Result<Report> {
    let mut report = Report::new(cap);
    let changes = changes_with_cache(workspace, index, since, cache)?;
    let mut unique_files: Vec<&str> = Vec::new();
    let mut seen_files: HashSet<&str> = HashSet::new();
    for (file, _) in &changes {
        if seen_files.insert(file.as_str()) {
            unique_files.push(file.as_str());
        }
    }
    let base = hoistable_dir_prefix(&unique_files, "base: ");
    if let Some(prefix) = &base {
        report.line(format!("base: {prefix}"));
    }
    let mut deferred: HashMap<(String, usize), Vec<Location>> = HashMap::new();
    for (pos, (file, change)) in changes.iter().enumerate() {
        referenced.insert(file.clone());
        let name = display_with_base(file, base.as_deref());
        match change {
            Change::Unindexed if fs::symlink_metadata(workspace.root.join(file)).is_err() => {
                report.line(format!("{name} · deleted"))
            }
            Change::Unindexed => report.line(format!("{name} · no current indexed source")),
            Change::StagedDiffers => report.line(format!("{name} · working tree differs from staged source. Use {} context --changes to inspect the current file.", workspace.justless())),
            Change::Empty => report.line(format!("{name} · empty after changes")),
            Change::FileLevel(what) | Change::Origin(what) => {
                report.line(format!("{name} · {what}"))
            }
            Change::Deleted(deletions) => {
                // If this file also has changed ranges right after, defer symbol
                // detail for any surviving symbol touched by both so its metadata
                // prints once and its snippets merge.
                let next_range_symbols: HashSet<usize> = changes
                    .get(pos + 1)
                    .and_then(|(next_file, next_change)| {
                        (next_file == file)
                            .then_some(next_change)
                            .and_then(|change| match change {
                                Change::Ranges(locations) => Some(locations),
                                _ => None,
                            })
                    })
                    .into_iter()
                    .flatten()
                    .filter_map(|&(start, end)| {
                        let location = Location {
                            file: file.clone(),
                            start,
                            end,
                        };
                        match resolve_location(index, &location) {
                            Resolution::Single { best, .. } => Some(best),
                            _ => None,
                        }
                    })
                    .collect();
                emit_deletions(
                    workspace,
                    cache,
                    index,
                    file,
                    deletions,
                    &next_range_symbols,
                    &mut deferred,
                    base.as_deref(),
                    &mut report,
                    referenced,
                )?;
            }
            Change::Ranges(locations) => {
                report.line(format!("{name} · {} changed ranges", locations.len()));
                emit_changed_ranges(
                    workspace,
                    cache,
                    index,
                    file,
                    locations,
                    &mut deferred,
                    base.as_deref(),
                    &mut report,
                    referenced,
                )?;
            }
        }
        if report.clipped {
            break;
        }
    }
    if changes.is_empty() {
        report.line(since.nothing_changed(workspace));
    }
    Ok(report)
}

fn surviving_symbol(index: &Index, file: &str, deletion: &Deletion) -> Option<(usize, Location)> {
    if deletion.after == 0 {
        return None;
    }
    // The lines on both sides of the removal belong to one symbol: it changed.
    let location = Location {
        file: file.to_owned(),
        start: deletion.after,
        end: deletion.after + 1,
    };
    let id = index
        .at(&location)
        .into_iter()
        .filter(|&id| {
            let definition = &index.definitions[id];
            let span = &definition.location;
            !matches!(definition.kind.as_str(), "file" | "module")
                && span.start <= deletion.after
                && deletion.after < span.end
        })
        .min_by_key(|&id| {
            let span = &index.definitions[id].location;
            span.end - span.start
        })?;
    Some((id, location))
}

fn emit_deletion_header(file: &str, deletion: &Deletion, base: Option<&str>, report: &mut Report) {
    const SHOWN: usize = 8;
    let name = display_with_base(file, base);
    let (first, last) = deletion.old;
    let (lines, previously) = if first == last {
        ("1 line".to_owned(), format!("previously line {first}"))
    } else {
        (
            format!("{} lines", last + 1 - first),
            format!("previously lines {first}-{last}"),
        )
    };
    let place = if deletion.after == 0 {
        format!("at the start of {name}")
    } else {
        format!("after {name}:{}", deletion.after)
    };
    let removed = if deletion.symbols.is_empty() {
        String::new()
    } else {
        let symbols: Vec<_> = deletion
            .symbols
            .iter()
            .map(|(name, kind)| format!("{name} [{kind}]"))
            .collect();
        format!(" · removed {}", symbols.join(", "))
    };
    report.line(format!("Deleted {lines} {place} ({previously}){removed}"));
    let shown: Vec<&str> = deletion
        .lines
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect();
    let strip = shared_indent_strip(&shown, MIN_TRIM_INDENT);
    for (offset, line) in shown.into_iter().enumerate() {
        let trimmed = strip_leading_indent(line, strip);
        report.line(format!("  -{} | {trimmed}", first + offset));
    }
    if deletion.lines.len() > SHOWN {
        report.line(format!(
            "  … and {} more deleted lines",
            deletion.lines.len() - SHOWN
        ));
    }
}

/// Deletions in one file for `context --changes`, grouped by surviving enclosing
/// symbol so its metadata prints once and overlapping snippets merge.
#[allow(clippy::too_many_arguments)]
fn emit_deletions(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    file: &str,
    deletions: &[Deletion],
    deferred_symbols: &HashSet<usize>,
    deferred: &mut HashMap<(String, usize), Vec<Location>>,
    base: Option<&str>,
    report: &mut Report,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    enum Entry<'a> {
        HeaderOnly(&'a Deletion),
        Symbol {
            id: usize,
            items: Vec<(&'a Deletion, Location)>,
        },
    }
    let mut entries: Vec<Entry<'_>> = Vec::with_capacity(deletions.len());
    let mut by_symbol: HashMap<usize, usize> = HashMap::new();
    for deletion in deletions {
        match surviving_symbol(index, file, deletion) {
            Some((id, location)) if deferred_symbols.contains(&id) => {
                deferred
                    .entry((file.to_owned(), id))
                    .or_default()
                    .push(location);
                entries.push(Entry::HeaderOnly(deletion));
            }
            Some((id, location)) => {
                if let Some(&slot) = by_symbol.get(&id) {
                    if let Entry::Symbol { items, .. } = &mut entries[slot] {
                        items.push((deletion, location));
                    }
                } else {
                    let slot = entries.len();
                    entries.push(Entry::Symbol {
                        id,
                        items: vec![(deletion, location)],
                    });
                    by_symbol.insert(id, slot);
                }
            }
            None => entries.push(Entry::HeaderOnly(deletion)),
        }
    }
    for entry in entries {
        if report.clipped {
            break;
        }
        match entry {
            Entry::HeaderOnly(deletion) => emit_deletion_header(file, deletion, base, report),
            Entry::Symbol { id, items } => {
                for (deletion, _) in &items {
                    emit_deletion_header(file, deletion, base, report);
                    if report.clipped {
                        break;
                    }
                }
                if !report.clipped {
                    let locations: Vec<&Location> = items.iter().map(|(_, loc)| loc).collect();
                    detail_multi_cached(
                        workspace,
                        cache,
                        index,
                        id,
                        &locations,
                        &[],
                        base,
                        report,
                        SnippetView::Report,
                        referenced,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Changed ranges in one file for `context --changes`, grouped by enclosing
/// symbol so each symbol's metadata prints once and overlapping snippets merge.
#[allow(clippy::too_many_arguments)]
fn emit_changed_ranges(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    file: &str,
    locations: &[(usize, usize)],
    deferred: &mut HashMap<(String, usize), Vec<Location>>,
    base: Option<&str>,
    report: &mut Report,
    referenced: &mut BTreeSet<String>,
) -> Result<()> {
    enum RangeEntry {
        Symbol {
            best: usize,
            ranges: Vec<(usize, usize)>,
            locations: Vec<Location>,
            overlapping: Vec<usize>,
            overlapping_seen: HashSet<usize>,
        },
        Standalone(Location),
    }
    let name = display_with_base(file, base);
    let mut entries: Vec<RangeEntry> = Vec::with_capacity(locations.len());
    let mut by_symbol: HashMap<usize, usize> = HashMap::new();
    for &(start, end) in locations {
        let location = Location {
            file: file.to_owned(),
            start,
            end,
        };
        match resolve_location(index, &location) {
            Resolution::Single { best, overlapping } => {
                if let Some(&slot) = by_symbol.get(&best) {
                    if let RangeEntry::Symbol {
                        ranges,
                        locations: group_locs,
                        overlapping: existing,
                        overlapping_seen,
                        ..
                    } = &mut entries[slot]
                    {
                        ranges.push((start, end));
                        group_locs.push(location);
                        if end > start {
                            for id in overlapping {
                                if overlapping_seen.insert(id) {
                                    existing.push(id);
                                }
                            }
                        }
                    }
                } else {
                    let slot = entries.len();
                    let mut group_locs = deferred
                        .remove(&(file.to_owned(), best))
                        .unwrap_or_default();
                    group_locs.push(location);
                    let keep_overlap = if end > start { overlapping } else { Vec::new() };
                    let overlapping_seen: HashSet<usize> = keep_overlap.iter().copied().collect();
                    entries.push(RangeEntry::Symbol {
                        best,
                        ranges: vec![(start, end)],
                        locations: group_locs,
                        overlapping: keep_overlap,
                        overlapping_seen,
                    });
                    by_symbol.insert(best, slot);
                }
            }
            Resolution::Multiple { .. } | Resolution::None => {
                entries.push(RangeEntry::Standalone(location));
            }
        }
    }
    for entry in entries {
        if report.clipped {
            break;
        }
        match entry {
            RangeEntry::Symbol {
                best,
                ranges,
                locations,
                overlapping,
                ..
            } => {
                let list: Vec<String> = ranges
                    .iter()
                    .map(|&(start, end)| format!("{start}-{end}"))
                    .collect();
                report.line(format!("Changed {name}:{}", list.join(", ")));
                if !report.clipped {
                    let loc_refs: Vec<&Location> = locations.iter().collect();
                    detail_multi_cached(
                        workspace,
                        cache,
                        index,
                        best,
                        &loc_refs,
                        &overlapping,
                        base,
                        report,
                        SnippetView::Report,
                        referenced,
                    )?;
                }
            }
            RangeEntry::Standalone(location) => {
                report.line(format!(
                    "Changed {name}:{}-{}",
                    location.start, location.end
                ));
                if !report.clipped {
                    at_location_cached(
                        workspace, cache, index, &location, base, report, None, referenced,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Changed line ranges per file against `HEAD`, the index with
/// [`Since::Staged`], or a merge base with [`Since::Base`]. Untracked files
/// count as changed throughout. Lines removed without a replacement are
/// reported apart, as deletions. Every path Git lists is kept: a change no
/// line range shows, such as a mode, a binary body, a symlink or a
/// submodule, is a [`Change::FileLevel`].
pub fn changes(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
) -> Result<Vec<(String, Change)>> {
    let mut cache = SourceCache::default();
    changes_with_cache(workspace, index, since, &mut cache)
}

fn changes_with_cache(
    workspace: &Workspace,
    index: &Index,
    since: &Since,
    cache: &mut SourceCache,
) -> Result<Vec<(String, Change)>> {
    let staged = matches!(since, Since::Staged);
    let inside = workspace.git(&["rev-parse", "--is-inside-work-tree"])?;
    ensure!(
        inside.status.success() && inside.stdout.starts_with(b"true"),
        "--changes needs a Git repository: {}",
        first_line(&inside.stderr)
    );
    let mut args = vec![
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        // A submodule's own settings must not hide a changed pointer.
        "--ignore-submodules=none",
        "--no-renames",
    ];
    let head = workspace.git(&["rev-parse", "--verify", "HEAD"])?;
    match since {
        Since::Staged => args.push("--cached"),
        // One commit and no dots: its tree against the working tree, so a
        // branch's commits and uncommitted edits both count.
        Since::Base { commit, .. } => args.push(commit),
        Since::Head if head.status.success() => args.push("HEAD"),
        Since::Head => {}
    }
    // Git's file-level listing, not the line hunks, decides what changed.
    let mut listing = args.clone();
    listing.extend(["--raw", "-z", "--no-abbrev", "--", "."]);
    let output = workspace.git(&listing)?;
    ensure!(
        output.status.success(),
        "git diff failed: {}",
        first_line(&output.stderr)
    );
    let mut tracked: BTreeMap<String, Raw> = raw_entries(&output.stdout)
        .into_iter()
        .filter_map(|(raw, mut paths)| Some((paths.pop()?, raw)))
        .collect();
    let mut new_files = BTreeSet::new();
    if !staged {
        let output = workspace.git(&[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ])?;
        ensure!(
            output.status.success(),
            "git ls-files failed: {}",
            first_line(&output.stderr)
        );
        new_files.extend(nul_paths(&output.stdout).map(str::to_owned));
        if !head.status.success() {
            let output = workspace.git(&["diff", "--cached", "--name-only", "-z", "--", "."])?;
            ensure!(output.status.success(), "could not list staged changes");
            new_files.extend(nul_paths(&output.stdout).map(str::to_owned));
        }
        tracked.retain(|file, _| !new_files.contains(file));
    }
    let origins = origins(workspace, &args, &tracked);
    let mut changes = Vec::new();
    for (file, raw) in tracked
        .iter()
        .map(|(file, raw)| (file, Some(raw)))
        .chain(new_files.iter().map(|file| (file, None)))
    {
        let untracked = raw.is_none();
        if let Some(origin) = origins.get(file) {
            changes.push((file.clone(), Change::Origin(origin.clone())));
        }
        let level = match raw {
            Some(raw) => raw.file_level(workspace, file),
            None => untracked_level(workspace, file),
        };
        if let Some((what, lines)) = &level {
            changes.push((file.clone(), Change::FileLevel(what.clone())));
            if !lines {
                continue;
            }
        }
        if !index.files.contains_key(file) {
            // The index skips binaries, so a tracked file's own patch says
            // whether its body changed, and whether in lines.
            let body = match raw {
                Some(raw) if raw.new_mode != ABSENT => body(&patch(workspace, &args, file)?),
                _ => Body::Lines,
            };
            match (body, raw) {
                (Body::Opaque, Some(raw)) => {
                    changes.push((file.clone(), Change::FileLevel(raw.opaque())))
                }
                // Only the mode changed, and that is listed above.
                (Body::Unchanged, _) if level.is_some() => {}
                _ => changes.push((file.clone(), Change::Unindexed)),
            }
            continue;
        }
        if staged {
            let difference = workspace.git(&["diff", "--quiet", "--", file])?;
            if !difference.status.success() {
                changes.push((file.clone(), Change::StagedDiffers));
                continue;
            }
        }
        let file_lines = cache.get_or_read(workspace, file)?.line_count();
        if file_lines == 0 {
            changes.push((file.clone(), Change::Empty));
            continue;
        }
        let mut deletions = Vec::new();
        let mut opaque = false;
        let locations = if untracked {
            vec![(1, file_lines)]
        } else {
            let output = patch(workspace, &args, file)?;
            opaque = body(&output) == Body::Opaque;
            let mut ranges = Vec::new();
            // Whether the removed lines that follow belong to the last deletion.
            let mut removing = false;
            for line in output.lines() {
                let Some(matches) = HUNK.captures(line) else {
                    if removing && let Some(text) = line.strip_prefix('-') {
                        let deletion: &mut Deletion =
                            deletions.last_mut().expect("deletion in progress");
                        deletion.lines.push(text.to_owned());
                    }
                    continue;
                };
                let number = |i: usize, default: usize| {
                    matches
                        .get(i)
                        .and_then(|value| value.as_str().parse::<usize>().ok())
                        .unwrap_or(default)
                };
                let (old_start, old_count) = (number(1, 0), number(2, 1));
                let (start, count) = (number(3, 0), number(4, 1));
                removing = count == 0;
                if count == 0 {
                    // A hunk with no new lines removed lines after line `start` of the
                    // current file. It changes no surviving line, so it must not be
                    // pinned on the line before it.
                    deletions.push(Deletion {
                        after: start,
                        old: (old_start, old_start + old_count.saturating_sub(1)),
                        symbols: Vec::new(),
                        lines: Vec::new(),
                        removed: Vec::new(),
                    });
                    continue;
                }
                let start = start.max(1).min(file_lines);
                ranges.push((
                    start,
                    start
                        .saturating_add(count.saturating_sub(1))
                        .min(file_lines),
                ));
            }
            ranges
        };
        let lined = !locations.is_empty() || !deletions.is_empty();
        if !deletions.is_empty() {
            deleted_symbols(workspace, file, since.rev(), &mut deletions);
            changes.push((
                file.clone(),
                Change::Deleted(std::mem::take(&mut deletions)),
            ));
        }
        if !locations.is_empty() || untracked {
            changes.push((file.clone(), Change::Ranges(locations)));
        }
        // Git lists the file, but no line shows the change: a binary body, a
        // file marked `-diff`, or anything else without a line diff.
        if let Some(raw) = raw
            && !lined
            && (opaque || level.is_none())
        {
            changes.push((file.clone(), Change::FileLevel(raw.opaque())));
        }
    }
    Ok(changes)
}

/// Git's mode for a path that does not exist on that side.
const ABSENT: &str = "000000";
const SYMLINK: &str = "120000";
const SUBMODULE: &str = "160000";

/// One path in `git diff --raw`: its modes before and after, its object id
/// after, and Git's status letter, with a score for a rename or copy.
struct Raw {
    old_mode: String,
    new_mode: String,
    new_id: String,
    status: String,
}

impl Raw {
    /// A change to the path as a whole, if any, and whether its lines can
    /// still be read, as a file's can after its mode changed. A symlink, a
    /// submodule or a change of type has no lines of its own.
    fn file_level(&self, workspace: &Workspace, file: &str) -> Option<(String, bool)> {
        let (old, new) = (self.old_mode.as_str(), self.new_mode.as_str());
        let what = if self.status.starts_with('T') {
            format!("type changed from {} to {}", kind(old), kind(new))
        } else if old == SUBMODULE || new == SUBMODULE {
            match (old, new) {
                (ABSENT, _) => "new submodule",
                (_, ABSENT) => "submodule removed",
                _ => "submodule changed",
            }
            .to_owned()
        } else if old == SYMLINK || new == SYMLINK {
            match (old, new) {
                (_, ABSENT) => "symlink deleted".to_owned(),
                (ABSENT, _) => format!("new symlink{}", self.target(workspace, file)),
                _ => format!("symlink target changed{}", self.target(workspace, file)),
            }
        } else if old != new && old != ABSENT && new != ABSENT {
            return Some((format!("mode {old} -> {new}"), true));
        } else {
            return None;
        };
        Some((what, false))
    }

    /// ` to TARGET` for a symlink: the staged blob, or the link on disk when
    /// Git compared the working tree.
    fn target(&self, workspace: &Workspace, file: &str) -> String {
        let target = if self.new_id.bytes().all(|byte| byte == b'0') {
            fs::read_link(workspace.root.join(file))
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        } else {
            workspace
                .git(&["cat-file", "blob", &self.new_id])
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        target.map_or_else(String::new, |target| format!(" to {target}"))
    }

    /// A body Git shows without a line diff.
    fn opaque(&self) -> String {
        if self.status.starts_with('A') {
            "added, binary or no line diff".into()
        } else {
            "binary or no line diff".into()
        }
    }
}

/// What a mode in `git diff --raw` holds.
fn kind(mode: &str) -> String {
    match mode {
        "100644" => "file".into(),
        "100755" => "executable file".into(),
        SYMLINK => "symlink".into(),
        SUBMODULE => "submodule".into(),
        _ => format!("mode {mode}"),
    }
}

/// An untracked path with no lines of its own: a symlink, or a nested
/// repository, which `git ls-files` lists as `DIR/`.
fn untracked_level(workspace: &Workspace, file: &str) -> Option<(String, bool)> {
    if file.ends_with('/') {
        return Some(("new nested Git repository".into(), false));
    }
    let path = workspace.root.join(file);
    if !fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
        return None;
    }
    let target = fs::read_link(&path)
        .map(|target| format!(" to {}", target.to_string_lossy()))
        .unwrap_or_default();
    Some((format!("new symlink{target}"), false))
}

/// Parses `git diff --raw -z`: a status record, then one path, or two for a
/// rename or copy. Paths that are not UTF-8 are skipped, as elsewhere.
fn raw_entries(bytes: &[u8]) -> Vec<(Raw, Vec<String>)> {
    let mut fields = bytes.split(|&byte| byte == 0);
    let mut entries = Vec::new();
    while let Some(record) = fields.next() {
        let Some(record) = std::str::from_utf8(record)
            .ok()
            .and_then(|record| record.strip_prefix(':'))
        else {
            continue;
        };
        let [old_mode, new_mode, _, new_id, status] = record.split(' ').collect::<Vec<_>>()[..]
        else {
            continue;
        };
        let count = if status.starts_with(['R', 'C']) { 2 } else { 1 };
        let paths: Vec<String> = fields
            .by_ref()
            .take(count)
            .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
            .collect();
        if paths.len() == count {
            entries.push((
                Raw {
                    old_mode: old_mode.to_owned(),
                    new_mode: new_mode.to_owned(),
                    new_id: new_id.to_owned(),
                    status: status.to_owned(),
                },
                paths,
            ));
        }
    }
    entries
}

/// Where each added path came from, by Git's rename and copy detection. The
/// change set itself keeps the deleted path and the added one apart, so a
/// rename reaches the users of both.
fn origins(
    workspace: &Workspace,
    args: &[&str],
    tracked: &BTreeMap<String, Raw>,
) -> BTreeMap<String, String> {
    let mut origins = BTreeMap::new();
    if !tracked.values().any(|raw| raw.status.starts_with('A')) {
        return origins;
    }
    let mut detect: Vec<&str> = args
        .iter()
        .copied()
        .filter(|arg| *arg != "--no-renames")
        .collect();
    detect.extend(["-M", "-C", "--raw", "-z", "--no-abbrev", "--", "."]);
    let Ok(output) = workspace.git(&detect) else {
        return origins;
    };
    if !output.status.success() {
        return origins;
    }
    for (raw, paths) in raw_entries(&output.stdout) {
        let how = match raw.status.chars().next() {
            Some('R') => "renamed",
            Some('C') => "copied",
            _ => continue,
        };
        let [from, to] = &paths[..] else {
            continue;
        };
        let similar = raw.status[1..]
            .parse::<u32>()
            .ok()
            .filter(|score| *score < 100)
            .map(|score| format!(", {score}% similar"))
            .unwrap_or_default();
        origins.insert(
            to.clone(),
            format!("{how} from {}{similar}", display_path(from)),
        );
    }
    origins
}

/// What a file's patch shows of its body.
#[derive(PartialEq)]
enum Body {
    Lines,
    /// Git said `Binary files … differ`: a binary, or a file marked `-diff`.
    Opaque,
    /// No hunk at all, as when only the mode changed.
    Unchanged,
}

fn body(patch: &str) -> Body {
    for line in patch.lines() {
        if HUNK.is_match(line) {
            return Body::Lines;
        }
        if (line.starts_with("Binary files ") && line.ends_with(" differ"))
            || line == "GIT binary patch"
        {
            return Body::Opaque;
        }
    }
    Body::Unchanged
}

/// `git diff` for one file with no context lines.
fn patch(workspace: &Workspace, args: &[&str], file: &str) -> Result<String> {
    let mut hunk = args.to_vec();
    hunk.extend(["--unified=0", "--", file]);
    let output = workspace.git(&hunk)?;
    ensure!(output.status.success(), "could not read diff for {file}");
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_listing_keeps_modes_and_both_paths_of_a_rename() {
        let zero = "0".repeat(40);
        let id = "a".repeat(40);
        let listing = format!(
            ":100755 100644 {id} {zero} M\0run.sh\0:100644 100644 {id} {id} R096\0old.rs\0new.rs\0:160000 160000 {id} {zero} M\0sub\0"
        );
        let entries = raw_entries(listing.as_bytes());
        let summary: Vec<(&str, &str, &str, Vec<&str>)> = entries
            .iter()
            .map(|(raw, paths)| {
                (
                    raw.old_mode.as_str(),
                    raw.new_mode.as_str(),
                    raw.status.as_str(),
                    paths.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("100755", "100644", "M", vec!["run.sh"]),
                ("100644", "100644", "R096", vec!["old.rs", "new.rs"]),
                ("160000", "160000", "M", vec!["sub"]),
            ]
        );
    }

    #[test]
    fn a_patch_without_hunks_is_binary_or_only_a_mode() {
        assert!(body("diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\n") == Body::Lines);
        assert!(
            body("diff --git a/g b/g\nindex 1..2 100644\nBinary files a/g and b/g differ\n")
                == Body::Opaque
        );
        assert!(body("diff --git a/x b/x\nold mode 100755\nnew mode 100644\n") == Body::Unchanged);
        assert!(body("") == Body::Unchanged);
    }

    fn temp_workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        for (rel, body) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, body).unwrap();
        }
        let workspace = Workspace::discover(Some(root)).unwrap();
        (dir, workspace)
    }

    fn init_git(workspace: &Workspace) {
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Test"][..],
            &["config", "user.email", "test@example.com"][..],
            &["add", "."][..],
            &["commit", "-qm", "init"][..],
        ] {
            let out = workspace.git(args).unwrap();
            assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
        }
    }

    #[test]
    fn query_exclude_leaves_out_matching_files_in_every_section() {
        let manifest = "[package]\nname = \"exdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod a;\npub mod callers;\npub mod checks;\npub mod util;\npub mod vendored;\n\n",
            "pub fn core_fn() -> u32 {\n    util::helper() + vendored::helper_dep()\n}\n",
        );
        let vendored = concat!(
            "pub fn helper_dep() -> u32 {\n    2\n}\n\n",
            "pub fn dup() -> u32 {\n    4\n}\n\n",
            "pub fn core_only_vendored() -> u32 {\n    5\n}\n\n",
            "pub fn vendored_caller() -> u32 {\n    crate::core_fn()\n}\n\n",
            "#[test]\nfn vendored_checks() {\n    assert_eq!(crate::core_fn(), 3);\n}\n",
        );
        let checks = concat!(
            "#[test]\nfn checks_core() {\n    assert_eq!(crate::core_fn(), 3);\n}\n\n",
            "#[test]\nfn indirect() {\n    assert_eq!(crate::vendored::vendored_caller(), 3);\n}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/a.rs", "pub fn dup() -> u32 {\n    3\n}\n"),
            ("src/util.rs", "pub fn helper() -> u32 {\n    1\n}\n"),
            (
                "src/callers.rs",
                "pub fn caller() -> u32 {\n    crate::core_fn()\n}\n",
            ),
            ("src/checks.rs", checks),
            ("src/vendored/mod.rs", vendored),
        ]);
        let index = Index::open(&workspace).unwrap();
        let root = &workspace.root;
        let report = |name: &str, globs: &[&str]| {
            query_report_with_files(
                &index,
                name,
                "all",
                8000,
                &Exclude::new(root, globs).unwrap(),
            )
            .map(|(report, _)| report.into_string())
        };

        // Without --exclude, nothing changes.
        let plain = report("core_fn", &[]).unwrap();
        assert_eq!(
            plain,
            query_report(&index, "core_fn", "all", 8000)
                .unwrap()
                .into_string()
        );
        for expected in [
            "vendored_caller",
            "helper_dep",
            "vendored_checks",
            "indirect",
        ] {
            assert!(plain.contains(expected), "{expected} in {plain}");
        }

        // Callers, dependencies and tests in excluded files are left out, and
        // tests are not reached through an excluded caller either.
        for globs in [
            &["src/vendored/**"][..],
            &["vendored"],
            &["*/vendored/*", "nothing/**"],
        ] {
            let out = report("core_fn", globs).unwrap();
            for kept in ["callers::caller", "util::helper", "checks::checks_core"] {
                assert!(out.contains(kept), "{globs:?}: {kept} in {out}");
            }
            for gone in ["vendored", "helper_dep", "indirect"] {
                assert!(!out.contains(gone), "{globs:?}: {gone} in {out}");
            }
        }

        // A name defined in excluded and kept files selects the kept one.
        let ambiguous = report("dup", &[]).unwrap_err().to_string();
        assert!(ambiguous.starts_with("ambiguous symbol dup"), "{ambiguous}");
        let picked = report("dup", &["src/vendored/**"]).unwrap();
        assert!(picked.starts_with("exdemo::a::dup [function]"), "{picked}");

        // A name defined only in excluded files is not found, says why, and
        // suggests only names from kept files.
        let gone = report("helper_dep", &["src/vendored/**"])
            .unwrap_err()
            .to_string();
        assert!(
            gone.contains("Its only definition is in an excluded file."),
            "{gone}"
        );
        let near = report("core_zzz", &[]).unwrap_err().to_string();
        assert!(near.contains("core_only_vendored"), "{near}");
        let near = report("core_zzz", &["src/vendored/**"])
            .unwrap_err()
            .to_string();
        assert!(near.contains("Did you mean: core_fn"), "{near}");
        assert!(!near.contains("core_only_vendored"), "{near}");

        // Bad globs are refused before anything runs.
        let invalid = Exclude::new(root, &["src/[oops"]).err().unwrap();
        assert!(
            format!("{invalid:#}").contains("invalid --exclude glob src/[oops"),
            "{invalid:#}"
        );
        let negated = Exclude::new(root, &["!src/a.rs"]).err().unwrap();
        assert!(
            negated.to_string().contains("without a leading `!`"),
            "{negated}"
        );
        assert!(Exclude::new(root, &[" "]).is_err());
    }

    #[test]
    fn query_groups_duplicate_edges_and_saves_bytes() {
        let manifest = "[package]\nname = \"hubdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib =
            "pub mod callers;\npub mod single;\n\npub fn core_fn(x: u32) -> u32 {\n    x + 1\n}\n";
        let mut callers = String::from(
            "use crate::core_fn;\n\npub fn heavy_caller() -> u32 {\n    let mut total = 0;\n",
        );
        for i in 0..8 {
            callers.push_str(&format!("    total += core_fn({i});\n"));
        }
        callers.push_str("    total\n}\n");
        let single = "use crate::core_fn;\n\npub fn single_caller() -> u32 {\n    core_fn(42)\n}\n";
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/callers.rs", &callers),
            ("src/single.rs", single),
        ]);
        let index = Index::open(&workspace).unwrap();

        let refs = query_report(&index, "core_fn", "references", 8000)
            .unwrap()
            .into_string();
        assert!(
            refs.contains(
                "  call from hubdemo::callers::heavy_caller at src/callers.rs:5,6,7,8,9,10,11,12\n"
            ),
            "{refs}"
        );
        assert_eq!(
            refs.matches("hubdemo::callers::heavy_caller").count(),
            1,
            "{refs}"
        );
        // Single-hit caller preserves the natural `file:line` format.
        assert!(
            refs.contains("  call from hubdemo::single::single_caller at src/single.rs:4\n"),
            "{refs}"
        );

        let deps = query_report(&index, "heavy_caller", "dependencies", 8000)
            .unwrap()
            .into_string();
        assert!(
            deps.contains("  call → hubdemo::core_fn [function] at src/lib.rs:4-6 (from :5,6,7,8,9,10,11,12)\n"),
            "{deps}"
        );
        assert!(
            !deps.contains("(from src/callers.rs:"),
            "same-file origin should omit redundant defining path:\n{deps}"
        );
        assert_eq!(
            deps.matches("hubdemo::core_fn [function]").count(),
            1,
            "{deps}"
        );

        // Measure byte reduction against ungrouped lines for the 8 repeated call sites.
        let ungrouped_refs: usize = (5..=12)
            .map(|line| {
                format!("  call from hubdemo::callers::heavy_caller at src/callers.rs:{line}\n")
                    .len()
            })
            .sum();
        let grouped_ref_line = refs
            .lines()
            .find(|line| line.contains("heavy_caller"))
            .unwrap()
            .len()
            + 1;
        assert!(
            grouped_ref_line * 4 < ungrouped_refs,
            "expected >75% reduction on 8-site caller: grouped={grouped_ref_line} vs ungrouped={ungrouped_refs}"
        );
    }

    #[test]
    fn query_all_view_balances_hub_references_dependencies_and_tests() {
        let manifest = "[package]\nname = \"balance\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let mut src = String::from(
            "pub fn dep_alpha(x: u32) -> u32 { x + 1 }\n\
             pub fn dep_beta(x: u32) -> u32 { x + 2 }\n\
             pub fn dep_gamma(x: u32) -> u32 { x + 3 }\n\
             pub fn hub_symbol(x: u32) -> u32 {\n\
                 dep_alpha(x) + dep_beta(x) + dep_gamma(x)\n\
             }\n",
        );
        for i in 0..30 {
            src.push_str(&format!(
                "pub fn consumer_{i:02}(x: u32) -> u32 {{ hub_symbol(x + {i}) }}\n"
            ));
        }
        src.push_str(
            "#[cfg(test)]\nmod tests {\n\
                 use super::*;\n\
                 #[test]\nfn test_hub_first() { assert_eq!(hub_symbol(1), 9); }\n\
                 #[test]\nfn test_hub_second() { assert_eq!(hub_symbol(2), 12); }\n\
             }\n",
        );
        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", &src)]);
        let index = Index::open(&workspace).unwrap();

        let cap = 1200;
        let out = query_report(&index, "hub_symbol", "all", cap)
            .unwrap()
            .into_string();
        assert!(out.len() <= cap, "len={} > {cap}\n{out}", out.len());
        assert!(out.contains("dep_alpha"), "dependencies starved:\n{out}");
        assert!(out.contains("dep_beta"), "dependencies starved:\n{out}");
        assert!(out.contains("dep_gamma"), "dependencies starved:\n{out}");
        assert!(out.contains("test_hub_first"), "tests starved:\n{out}");
        assert!(out.contains("test_hub_second"), "tests starved:\n{out}");

        // Exact clipped count for references: shown + omitted == total incoming groups.
        let shown_refs = out
            .lines()
            .filter(|line| line.starts_with("  call from "))
            .count();
        let clip_line = out
            .lines()
            .find(|line| line.contains("… +") && line.contains("more reference"))
            .unwrap_or_else(|| panic!("expected clipped references note:\n{out}"));
        let omitted: usize = clip_line
            .split("… +")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // 30 consumers + 2 tests call hub_symbol directly.
        assert_eq!(shown_refs + omitted, 32, "{out}");

        // Single view `--view callers` also reports exact `… +N more callers`.
        let callers = query_report(&index, "hub_symbol", "callers", 500)
            .unwrap()
            .into_string();
        assert!(callers.len() <= 500, "{callers}");
        assert!(callers.contains("more caller"), "{callers}");
    }

    #[test]
    fn changed_deduplicates_enclosing_symbol_and_merges_snippets() {
        let manifest = "[package]\nname = \"chdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let mut lines = vec![
            "pub fn helper(v: u32) -> u32 { v * 2 }".to_owned(),
            String::new(),
            "pub fn process_order(seed: u32) -> u32 {".to_owned(),
            "    let mut acc = helper(seed);".to_owned(),
        ];
        for i in 1..=36 {
            lines.push(format!("    acc += {i}; // step_{i:02}"));
        }
        lines.push("    acc".to_owned());
        lines.push("}".to_owned());
        lines.push("#[cfg(test)]".to_owned());
        lines.push("mod tests {".to_owned());
        lines.push("    #[test]".to_owned());
        lines.push(
            "    fn test_process_order() { assert!(super::process_order(1) > 0); }".to_owned(),
        );
        lines.push("}".to_owned());
        let original = format!("{}\n", lines.join("\n"));

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            (".gitignore", "/.justless/\n"),
            ("src/lib.rs", &original),
        ]);
        init_git(&workspace);

        // Make 3 edits inside `process_order`: two overlapping ±3 windows (step_10, step_13)
        // and one distant window (step_34), plus a pure deletion at step_22.
        let edited = original
            .replace("acc += 10; // step_10", "acc += 100; // step_10")
            .replace("acc += 13; // step_13", "acc += 130; // step_13")
            .replace("    acc += 22; // step_22\n", "")
            .replace("acc += 34; // step_34", "acc += 340; // step_34");
        fs::write(workspace.root.join("src/lib.rs"), &edited).unwrap();

        let index = Index::open(&workspace).unwrap();
        let out = changed_report(&workspace, &index, &Since::Head, 12_000)
            .unwrap()
            .into_string();

        // Symbol header, calls, related test, and Declaration line appear ONCE.
        assert_eq!(
            out.matches("chdemo::process_order [function]").count(),
            1,
            "{out}"
        );
        assert_eq!(out.matches("  calls chdemo::helper").count(), 1, "{out}");
        assert_eq!(
            out.matches("  related test: chdemo::tests::test_process_order")
                .count(),
            1,
            "{out}"
        );
        assert_eq!(
            out.matches("  Declaration starts at src/lib.rs:3").count(),
            1,
            "{out}"
        );
        // Overlapping hunks merge cleanly without repeating lines in the overlap.
        assert_eq!(out.matches("step_11").count(), 1, "{out}");
        assert_eq!(out.matches("step_12").count(), 1, "{out}");
        assert!(out.contains("step_10"), "{out}");
        assert!(out.contains("step_13"), "{out}");
        assert!(out.contains("step_34"), "{out}");
        assert!(out.contains("\n  …\n"), "expected window separator:\n{out}");
        // Compare against ungrouped baseline (calling detail once per hunk + deletion).
        let mut ungrouped = Report::new(12_000);
        for line in [14usize, 17, 25, 37] {
            let loc = Location {
                file: "src/lib.rs".into(),
                start: line,
                end: line,
            };
            at_location(&workspace, &index, &loc, &mut ungrouped, None).unwrap();
        }
        let ungrouped_len = ungrouped.into_string().len();
        assert!(
            out.len() * 10 < ungrouped_len * 7,
            "expected >30% byte reduction: grouped={} vs ungrouped={ungrouped_len}\n{out}",
            out.len()
        );
    }

    #[test]
    fn from_run_deduplicates_enclosing_symbol_and_merges_snippets() {
        let manifest = "[package]\nname = \"rundemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let mut lines = vec![
            "pub fn helper(v: u32) -> u32 { v * 2 }".to_owned(),
            String::new(),
            "pub fn compute(seed: u32) -> u32 {".to_owned(),
            "    let mut acc = helper(seed);".to_owned(),
        ];
        for i in 1..=36 {
            lines.push(format!("    acc += {i}; // line_{i:02}"));
        }
        lines.push("    acc".to_owned());
        lines.push("}".to_owned());
        lines.push("#[cfg(test)]".to_owned());
        lines.push("mod tests {".to_owned());
        lines.push("    #[test]".to_owned());
        lines.push("    fn test_compute() { assert!(super::compute(1) > 0); }".to_owned());
        lines.push("}".to_owned());
        let src = format!("{}\n", lines.join("\n"));

        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", &src)]);
        let index = Index::open(&workspace).unwrap();

        // Create a real archived run with 3 diagnostics inside `compute`:
        // lines 14 & 17 (overlapping ±3 windows) and line 38 (disjoint window).
        let run_dir = workspace.state.join("runs/run-multi01");
        fs::create_dir_all(&run_dir).unwrap();
        let stderr = "src/lib.rs:14:5: error[E0308]: mismatch A\n\
                      src/lib.rs:17:5: error[E0308]: mismatch B\n\
                      src/lib.rs:38:5: error[E0308]: mismatch C\n";
        fs::write(run_dir.join("stdout"), "").unwrap();
        fs::write(run_dir.join("stderr"), stderr).unwrap();
        let digest = index.files["src/lib.rs"].clone();
        let record = serde_json::json!({
            "id": "run-multi01",
            "status": 1,
            "raw_bytes": stderr.len(),
            "preview_bytes": stderr.len(),
            "diagnostics": [
                {"location": {"file": "src/lib.rs", "start": 14, "end": 14}, "stream": "stderr", "log_line": 1},
                {"location": {"file": "src/lib.rs", "start": 17, "end": 17}, "stream": "stderr", "log_line": 2},
                {"location": {"file": "src/lib.rs", "start": 38, "end": 38}, "stream": "stderr", "log_line": 3}
            ],
            "source_digests": {"src/lib.rs": digest}
        });
        fs::write(run_dir.join("record.json"), record.to_string()).unwrap();

        let (_, out, source_bytes, _) =
            from_run_report(&workspace, &index, "run-multi01", 12_000).unwrap();
        // Every diagnostic header & Replay command is preserved.
        assert!(out.contains("src/lib.rs:14 · log stderr:1"), "{out}");
        assert!(out.contains("src/lib.rs:17 · log stderr:2"), "{out}");
        assert!(out.contains("src/lib.rs:38 · log stderr:3"), "{out}");
        // Symbol metadata prints ONCE.
        assert_eq!(
            out.matches("rundemo::compute [function]").count(),
            1,
            "{out}"
        );
        assert_eq!(out.matches("  calls rundemo::helper").count(), 1, "{out}");
        assert_eq!(
            out.matches("  related test: rundemo::tests::test_compute")
                .count(),
            1,
            "{out}"
        );
        assert_eq!(
            out.matches("  Declaration starts at src/lib.rs:3").count(),
            1,
            "{out}"
        );
        // Overlapping ±3 lines (14..=17) print ONCE; disjoint window is separated by `  …`.
        assert_eq!(out.matches("line_11").count(), 1, "{out}");
        assert_eq!(out.matches("line_12").count(), 1, "{out}");
        assert!(out.contains("\n  …\n"), "{out}");
        assert!(
            source_bytes > 0 && source_bytes < out.len(),
            "source={source_bytes}, len={}",
            out.len()
        );

        // Compare source section size against 3 ungrouped `at_location` calls.
        let mut ungrouped = Report::new(12_000);
        for line in [14usize, 17, 38] {
            let loc = Location {
                file: "src/lib.rs".into(),
                start: line,
                end: line,
            };
            at_location(&workspace, &index, &loc, &mut ungrouped, None).unwrap();
        }
        let ungrouped_source = ungrouped.into_string().len();
        assert!(
            source_bytes * 10 < ungrouped_source * 6,
            "expected >40% source byte reduction: grouped={source_bytes} vs ungrouped={ungrouped_source}\n{out}"
        );
    }

    #[test]
    fn shared_indent_trimming_preserves_line_numbers_and_relative_indent() {
        let lines_4 = [
            "    if cond {",
            "        work();",
            "",
            "        done();",
            "    }",
        ];
        assert_eq!(shared_indent_strip(&lines_4, MIN_TRIM_INDENT), 4);
        assert_eq!(strip_leading_indent(lines_4[0], 4), "if cond {");
        assert_eq!(strip_leading_indent(lines_4[1], 4), "    work();");
        assert_eq!(strip_leading_indent(lines_4[2], 4), "");

        // Fewer than 4 leading spaces stay untouched.
        let lines_2 = ["  let a = 1;", "    let b = 2;"];
        assert_eq!(shared_indent_strip(&lines_2, MIN_TRIM_INDENT), 0);

        // Tab indentation (1 tab = 4 visual columns) trims cleanly while keeping relative tabs.
        let lines_tab = ["\t\tif ok {", "\t\t\treturn nil", "\t\t}"];
        assert_eq!(shared_indent_strip(&lines_tab, MIN_TRIM_INDENT), 2);
        assert_eq!(strip_leading_indent(lines_tab[0], 2), "if ok {");
        assert_eq!(strip_leading_indent(lines_tab[1], 2), "\treturn nil");

        // End-to-end `snippets_trimmed` trims shared indent on deeply nested code
        // while keeping exact line numbers and relative indentation.
        let src = concat!(
            "pub mod outer {\n",
            "    pub mod inner {\n",
            "        pub fn run(x: i32) -> i32 {\n",
            "            if x > 0 {\n",
            "                let y = x * 2;\n",
            "\n",
            "                y + 1\n",
            "            } else {\n",
            "                0\n",
            "            }\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"indentctx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", src),
        ]);
        let mut trimmed = Report::new(8000);
        snippets_trimmed(
            &workspace,
            "src/lib.rs",
            &[(4, 10)],
            MIN_TRIM_INDENT,
            &mut trimmed,
        )
        .unwrap();
        let shown = trimmed.into_string();
        assert!(shown.contains("  4 | if x > 0 {\n"), "{shown}");
        assert!(shown.contains("  5 |     let y = x * 2;\n"), "{shown}");
        assert!(shown.contains("  6 | \n"), "{shown}");
        assert!(shown.contains("  7 |     y + 1\n"), "{shown}");
        assert!(shown.contains("  8 | } else {\n"), "{shown}");
        assert!(shown.contains("  9 |     0\n"), "{shown}");
        assert!(shown.contains("  10 | }\n"), "{shown}");
        assert!(!shown.contains("  4 |             if"), "{shown}");

        // `context --at` also trims deeply nested (8+ space) blocks while keeping
        // single-level 4-space bodies aligned with `seen::Memory::show`.
        let index = Index::open(&workspace).unwrap();
        let mut at_report = Report::new(8000);
        at_location(
            &workspace,
            &index,
            &Location {
                file: "src/lib.rs".into(),
                start: 7,
                end: 7,
            },
            &mut at_report,
            None,
        )
        .unwrap();
        let at_out = at_report.into_string();
        assert!(at_out.contains("  4 | if x > 0 {\n"), "{at_out}");
        assert!(at_out.contains("  5 |     let y = x * 2;\n"), "{at_out}");
    }

    #[test]
    fn query_report_dedups_same_file_origin_and_keeps_cross_file_origin() {
        let manifest =
            "[package]\nname = \"origindemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod sub;\n\n",
            "pub fn leaf(x: u32) -> u32 {\n",
            "    x + 1\n",
            "}\n",
        );
        let sub = concat!(
            "use crate::leaf;\n\n",
            "pub fn caller(x: u32) -> u32 {\n",
            "    let a = leaf(x);\n",
            "    let b = leaf(a);\n",
            "    b\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/deep/nested/sub.rs", sub),
        ]);
        // Wire `#[path = "deep/nested/sub.rs"] pub mod sub;` to test long path savings.
        fs::write(
            workspace.root.join("src/lib.rs"),
            format!("#[path = \"deep/nested/sub.rs\"]\n{lib}"),
        )
        .unwrap();
        let index = Index::open(&workspace).unwrap();
        let deps = query_report(&index, "caller", "dependencies", 8000)
            .unwrap()
            .into_string();
        assert!(deps.contains("at src/deep/nested/sub.rs:3-7\n"), "{deps}");
        assert!(
            deps.contains("  call → origindemo::sub::leaf")
                || deps.contains(
                    "  call → origindemo::leaf [function] at src/lib.rs:4-6 (from :4,5)\n"
                ),
            "{deps}"
        );
        assert!(
            !deps.contains("(from src/deep/nested/sub.rs:"),
            "same-file origin must not repeat long path:\n{deps}"
        );
    }

    #[test]
    fn source_cache_reads_multi_symbol_file_once_and_hoists_deep_query_prefix() {
        // 1. Multi-symbol `context --at` across one file reads disk exactly once.
        let mut py = String::new();
        for i in 0..8 {
            py.push_str(&format!("def step_{i}(x):\n    return x + {i}\n\n"));
        }
        let (_dir1, ws1) = temp_workspace(&[("multi.py", &py)]);
        let idx1 = Index::open(&ws1).unwrap();
        let mut cache = SourceCache::default();
        let first = at_report_cached(&ws1, &mut cache, &idx1, "multi.py:1-24", 8000, None)
            .unwrap()
            .into_string();
        assert_eq!(
            cache.reads(),
            1,
            "multi-symbol context --at must read file once"
        );
        let second = at_report_cached(&ws1, &mut cache, &idx1, "multi.py:1-24", 8000, None)
            .unwrap()
            .into_string();
        assert_eq!(cache.reads(), 1, "repeat lookup must stay cached");
        assert_eq!(first, second);

        // 2. Deep `>= 2`-segment paths in `query` and `path` hoist `  base: <dir>/`
        // while preserving every filename, line number, and edge kind.
        let (_dir2, ws2) = temp_workspace(&[
            (
                "packages/billing/src/core.py",
                "def compute_fee(amount):\n    return amount * 2\n",
            ),
            (
                "packages/billing/src/api.py",
                "from core import compute_fee\n\ndef handle_invoice(amount):\n    return compute_fee(amount)\n",
            ),
            (
                "packages/billing/src/cli.py",
                "from core import compute_fee\n\ndef run_billing(amount):\n    return compute_fee(amount)\n",
            ),
            (
                "packages/billing/src/batch.py",
                "from api import handle_invoice\n\ndef run_batch(amount):\n    return handle_invoice(amount)\n",
            ),
        ]);
        let idx2 = Index::open(&ws2).unwrap();
        let refs = query_report(&idx2, "compute_fee", "callers", 8000)
            .unwrap()
            .into_string();
        assert!(
            refs.contains("  base: packages/billing/src/\n"),
            "expected hoisted base prefix:\n{refs}"
        );
        assert!(refs.contains("at api.py:4\n"), "{refs}");
        assert!(refs.contains("at cli.py:4\n"), "{refs}");
        assert!(
            !refs.contains("at packages/billing/src/api.py:4"),
            "hoisted location must not repeat prefix:\n{refs}"
        );

        let route = path_report(&idx2, "run_batch", "compute_fee", 8000)
            .unwrap()
            .into_string();
        assert!(
            route.contains("  base: packages/billing/src/\n"),
            "expected hoisted base prefix in path:\n{route}"
        );
        assert!(route.contains("at batch.py:4 →"), "{route}");
        assert!(route.contains("at api.py:4 →"), "{route}");
        assert!(route.contains("at core.py:1-2\n"), "{route}");
    }

    #[test]
    fn detail_multi_groups_repeated_call_sites_without_losing_lines() {
        let manifest = "[package]\nname = \"callsites\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let src = concat!(
            "pub fn helper(v: u32) -> u32 { v + 1 }\n\n",
            "pub fn pipeline(x: u32) -> u32 {\n",
            "    let a = helper(x);\n",
            "    let b = helper(a);\n",
            "    helper(b)\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", src)]);
        let index = Index::open(&workspace).unwrap();
        let mut cache = SourceCache::default();
        let out = at_report_cached(&workspace, &mut cache, &index, "src/lib.rs:5", 8000, None)
            .unwrap()
            .into_string();
        assert_eq!(cache.reads(), 1);
        assert_eq!(out.matches("  calls callsites::helper").count(), 1, "{out}");
        assert!(
            out.contains("(from :4,5,6)\n"),
            "all repeated call-site line numbers must survive on one line:\n{out}"
        );
    }

    #[test]
    fn query_path_context_and_pack_record_graph_telemetry_only_with_state() {
        let manifest = "[package]\nname = \"gstat\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib =
            "pub mod caller;\npub mod entry;\n\npub fn core_fn(x: u32) -> u32 {\n    x + 1\n}\n";
        let caller =
            "use crate::core_fn;\n\npub fn middle_fn(v: u32) -> u32 {\n    core_fn(v) * 2\n}\n";
        let entry = "use crate::caller::middle_fn;\n\npub fn entry_fn(n: u32) -> u32 {\n    middle_fn(n)\n}\n";
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/caller.rs", caller),
            ("src/entry.rs", entry),
        ]);
        init_git(&workspace);
        let index = Index::open(&workspace).unwrap();

        query(&index, "core_fn", "references", 4096, &Exclude::default()).unwrap();
        let after_query = justless_state::history::graph_usage(&workspace);
        assert_eq!(after_query.calls, 1, "{after_query:?}");
        assert_eq!(after_query.by_command.get("query"), Some(&1));
        assert_eq!(
            after_query.referenced_file_bytes,
            (lib.len() + caller.len()) as u64,
            "{after_query:?}"
        );
        assert!(after_query.shown_bytes > 0);

        path(&index, "entry_fn", "core_fn", 4096).unwrap();
        let after_path = justless_state::history::graph_usage(&workspace);
        assert_eq!(after_path.calls, 2, "{after_path:?}");
        assert_eq!(after_path.by_command.get("path"), Some(&1));
        assert_eq!(
            after_path.referenced_file_bytes - after_query.referenced_file_bytes,
            (entry.len() + caller.len() + lib.len()) as u64,
            "{after_path:?}"
        );

        at(&workspace, &index, "src/caller.rs:4", 4096, None).unwrap();
        symbol(&workspace, &index, "core_fn", 4096, None).unwrap();
        changed(&workspace, &index, &Since::Head, 4096).unwrap();
        crate::pack::pack(&workspace, &index, "core_fn", 4096, None).unwrap();

        let total = justless_state::history::graph_usage(&workspace);
        assert_eq!(total.calls, 6, "{total:?}");
        assert_eq!(total.by_command.get("query"), Some(&1));
        assert_eq!(total.by_command.get("path"), Some(&1));
        assert_eq!(total.by_command.get("context"), Some(&3));
        assert_eq!(total.by_command.get("pack"), Some(&1));
        assert!(total.shown_bytes > after_path.shown_bytes);
        assert!(total.referenced_file_bytes > after_path.referenced_file_bytes);

        // Removing `.justless/` keeps `query`, `path`, and `pack` fail-silent with no state created.
        fs::remove_dir_all(&workspace.state).unwrap();
        assert!(!workspace.state.exists());
        query(&index, "core_fn", "references", 4096, &Exclude::default()).unwrap();
        path(&index, "entry_fn", "core_fn", 4096).unwrap();
        crate::pack::pack(&workspace, &index, "core_fn", 4096, None).unwrap();
        assert!(
            !workspace.state.exists(),
            "query, path, and pack must stay silent and not create .justless/ when absent"
        );
    }

    #[test]
    fn query_struct_and_deep_helper_surface_related_tests() {
        let manifest = "[package]\nname = \"reachdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let mut src = String::from(concat!(
            "pub struct StickyBox { pub limit: usize }\n",
            "impl StickyBox {\n",
            "    pub fn new(limit: usize) -> Self { Self { limit } }\n",
            "    pub fn commit(&mut self, n: usize) -> usize { self.limit + n }\n",
            "}\n",
            "pub fn compact_with(b: &mut StickyBox) -> usize { b.commit(1) }\n",
            "pub fn leaf_helper(x: u32) -> u32 { x + 1 }\n",
        ));
        for i in 1..=9 {
            let prev = if i == 1 {
                "leaf_helper".to_owned()
            } else {
                format!("layer_{}", i - 1)
            };
            src.push_str(&format!(
                "pub fn layer_{i}(x: u32) -> u32 {{ {prev}(x) }}\n"
            ));
        }
        src.push_str(concat!(
            "#[cfg(test)]\nmod tests {\n",
            "    use super::*;\n",
            "    #[test]\n    fn direct_box_ref() { let _b = StickyBox { limit: 1 }; }\n",
            "    #[test]\n    fn commits_box() { let mut b = StickyBox::new(2); assert_eq!(b.commit(3), 5); }\n",
            "    #[test]\n    fn indirect_box() { let mut b = StickyBox::new(2); assert_eq!(compact_with(&mut b), 3); }\n",
            "    #[test]\n    fn tests_deep_chain() { assert_eq!(layer_9(1), 2); }\n",
            "}\n",
        ));
        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", &src)]);
        let index = Index::open(&workspace).unwrap();

        let struct_out = query_report(&index, "StickyBox", "all", 8000)
            .unwrap()
            .into_string();
        assert!(
            !struct_out.contains("No related tests found"),
            "{struct_out}"
        );
        assert!(
            struct_out.contains("related test (1 call hops): reachdemo::tests::direct_box_ref"),
            "{struct_out}"
        );
        assert!(
            struct_out.contains("related test (1 call hops): reachdemo::tests::commits_box"),
            "{struct_out}"
        );
        assert!(
            struct_out.contains("related test (1 call hops): reachdemo::tests::indirect_box")
                || struct_out
                    .contains("related test (2 call hops): reachdemo::tests::indirect_box"),
            "{struct_out}"
        );

        let deep_out = query_report(&index, "leaf_helper", "tests", 8000)
            .unwrap()
            .into_string();
        assert!(
            deep_out.contains("related test (10 call hops): reachdemo::tests::tests_deep_chain"),
            "{deep_out}"
        );
    }

    #[test]
    fn query_rust_module_surfaces_backing_file_defines_callers_deps_tests_and_respects_budget_and_exclude()
     {
        let manifest = "[package]\nname = \"moddemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod core_util;\n",
            "pub mod gate;\n",
            "pub mod callers;\n",
            "pub mod multi;\n",
            "pub mod inline_helpers {\n",
            "    pub fn noop() -> u32 { 1 }\n",
            "}\n",
        );
        let core_util = "pub fn normalize_key(v: u32) -> u32 { v * 2 }\n";
        let gate = concat!(
            "use crate::core_util::normalize_key;\n\n",
            "pub enum Verdict { Allow, Deny }\n\n",
            "pub fn check(v: u32) -> Verdict {\n",
            "    if normalize_key(v) > 0 { Verdict::Allow } else { Verdict::Deny }\n",
            "}\n\n",
            "#[cfg(test)]\nmod tests {\n",
            "    use super::*;\n",
            "    #[test]\n    fn gate_unit_test() { let _ = check(1); }\n",
            "}\n",
        );
        let callers = concat!(
            "use crate::gate::{self, Verdict};\n\n",
            "pub fn run_gate(v: u32) -> bool {\n",
            "    matches!(gate::check(v), Verdict::Allow)\n",
            "}\n\n",
            "#[cfg(test)]\nmod tests {\n",
            "    #[test]\n    fn external_gate_test() { assert!(super::run_gate(2)); }\n",
            "}\n",
        );
        let multi_mod = "pub mod sub;\npub fn entry() -> u32 { sub::leaf() }\n";
        let multi_sub = "pub fn leaf() -> u32 { 7 }\n";

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/core_util.rs", core_util),
            ("src/gate.rs", gate),
            ("src/callers.rs", callers),
            ("src/multi/mod.rs", multi_mod),
            ("src/multi/sub.rs", multi_sub),
        ]);
        let index = Index::open(&workspace).unwrap();

        // Full `all` view surfaces backing file, defined API, external callers,
        // external dependencies, in-module tests, and external tests.
        let full = query_report(&index, "gate", "all", 8000)
            .unwrap()
            .into_string();
        assert!(
            full.starts_with("moddemo::gate [module] at src/lib.rs:2\n  file: src/gate.rs\n"),
            "{full}"
        );
        assert!(
            full.contains("  defines check [function] at :5-7"),
            "{full}"
        );
        assert!(full.contains("  defines Verdict [enum] at :3"), "{full}");
        assert!(
            full.contains("call from moddemo::callers::run_gate at src/callers.rs:4 → check"),
            "{full}"
        );
        assert!(
            full.contains("call → moddemo::core_util::normalize_key [function] at src/core_util.rs:1 (from :6)"),
            "{full}"
        );
        assert!(
            full.contains("related test (in module): moddemo::gate::tests::gate_unit_test"),
            "{full}"
        );
        assert!(
            full.contains(
                "related test (2 call hops): moddemo::callers::tests::external_gate_test"
            ),
            "{full}"
        );

        // `--view definition` shows header + backing file only.
        let def_only = query_report(&index, "gate", "definition", 8000)
            .unwrap()
            .into_string();
        assert_eq!(
            def_only,
            "moddemo::gate [module] at src/lib.rs:2\n  file: src/gate.rs\n"
        );

        // `--view callers` keeps only external call edges.
        let callers_only = query_report(&index, "gate", "callers", 8000)
            .unwrap()
            .into_string();
        assert!(
            callers_only.contains("call from moddemo::callers::run_gate"),
            "{callers_only}"
        );
        assert!(!callers_only.contains("  defines "), "{callers_only}");
        assert!(!callers_only.contains("related test"), "{callers_only}");

        // `--view tests` includes both in-module and external tests.
        let tests_only = query_report(&index, "gate", "tests", 8000)
            .unwrap()
            .into_string();
        assert!(tests_only.contains("gate_unit_test"), "{tests_only}");
        assert!(tests_only.contains("external_gate_test"), "{tests_only}");

        // `--exclude` drops callers and external tests from excluded files.
        let exclude = Exclude::new(&workspace.root, &["src/callers.rs"]).unwrap();
        let (excluded_report, _) =
            query_report_with_files(&index, "gate", "all", 8000, &exclude).unwrap();
        let excluded_out = excluded_report.into_string();
        assert!(excluded_out.contains("gate_unit_test"), "{excluded_out}");
        assert!(!excluded_out.contains("callers"), "{excluded_out}");
        assert!(
            !excluded_out.contains("external_gate_test"),
            "{excluded_out}"
        );

        // Tight budget stays within cap cleanly.
        let tight = query_report(&index, "gate", "all", 350)
            .unwrap()
            .into_string();
        assert!(tight.len() <= 350, "len={} > 350\n{tight}", tight.len());
        assert!(tight.contains("  file: src/gate.rs\n"), "{tight}");

        // Multi-file directory module notes its submodule file count.
        let multi = query_report(&index, "multi", "definition", 8000)
            .unwrap()
            .into_string();
        assert_eq!(
            multi,
            "moddemo::multi [module] at src/lib.rs:4\n  file: src/multi/mod.rs (+1 submodule file)\n"
        );

        // Inline `mod inline_helpers { ... }` keeps normal non-file-backed behavior.
        let inline = query_report(&index, "inline_helpers", "all", 8000)
            .unwrap()
            .into_string();
        assert!(!inline.contains("  file: "), "{inline}");
        assert!(inline.contains("No matching references found."), "{inline}");
    }

    #[test]
    fn path_avoids_mega_hub_and_generic_hub_detours_with_fallback_and_explicit_endpoints() {
        let manifest = "[package]\nname = \"pathhub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod workspace;\n",
            "pub mod err;\n",
            "pub mod ticket;\n",
            "pub mod sticky;\n",
            "pub mod alpha;\n",
            "pub mod compact;\n",
            "pub mod isolated;\n",
            "pub mod callers;\n",
        );
        let workspace_mod = "pub struct Workspace;\n";
        let err_mod = "pub struct Error;\n";
        let ticket_mod = "pub struct Ticket;\n";
        let sticky_mod = "pub struct StickyCache;\n";
        let alpha_mod = concat!(
            "use crate::workspace::Workspace;\n",
            "use crate::err::Error;\n",
            "use crate::sticky::StickyCache;\n",
            "use crate::ticket::Ticket;\n",
            "use crate::compact::compact_live_zone;\n\n",
            "pub struct AlphaShared {\n",
            "    pub ws: Workspace,\n",
            "    pub sticky: StickyCache,\n",
            "}\n\n",
            "impl AlphaShared {\n",
            "    pub fn plan(&self) {\n",
            "        compact_live_zone(&self.ws, &self.sticky);\n",
            "    }\n",
            "}\n\n",
            "pub fn send_job(_e: Error, _t: Ticket) {}\n",
        );
        let compact_mod = concat!(
            "use crate::workspace::Workspace;\n",
            "use crate::err::Error;\n",
            "use crate::sticky::StickyCache;\n",
            "use crate::ticket::Ticket;\n\n",
            "pub fn compact_live_zone(ws: &Workspace, _sticky: &StickyCache) {\n",
            "    deep_target(ws);\n",
            "}\n\n",
            "pub fn deep_target(_ws: &Workspace) {}\n\n",
            "pub fn recv_job(_e: Error, _t: Ticket) {}\n\n",
            "#[cfg(test)]\nmod tests {\n",
            "    use crate::alpha::AlphaShared;\n",
            "    use crate::sticky::StickyCache;\n",
            "    use crate::workspace::Workspace;\n",
            "    #[test]\n",
            "    fn test_shortcut() {\n",
            "        let s = AlphaShared { ws: Workspace, sticky: StickyCache };\n",
            "        super::deep_target(&s.ws);\n",
            "    }\n",
            "}\n",
        );
        let isolated_mod = concat!(
            "use crate::workspace::Workspace;\n\n",
            "pub fn isolated_stats(_ws: &Workspace) {}\n",
        );
        // Give `Workspace` > 64 incoming references (mega-hub) and `Error` >= 4
        // incoming references (generic utility bridge).
        let mut callers_mod =
            String::from("use crate::workspace::Workspace;\nuse crate::err::Error;\n");
        for i in 0..70 {
            callers_mod.push_str(&format!("pub fn caller_{i}(_ws: &Workspace) {{}}\n"));
        }
        for i in 0..5 {
            callers_mod.push_str(&format!("pub fn err_caller_{i}(_e: Error) {{}}\n"));
        }

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/workspace.rs", workspace_mod),
            ("src/err.rs", err_mod),
            ("src/ticket.rs", ticket_mod),
            ("src/sticky.rs", sticky_mod),
            ("src/alpha.rs", alpha_mod),
            ("src/compact.rs", compact_mod),
            ("src/isolated.rs", isolated_mod),
            ("src/callers.rs", &callers_mod),
        ]);
        let index = Index::open(&workspace).unwrap();

        // 1. 2-hop domain path via `AlphaShared::plan` (call) beats mega-hub `Workspace`.
        let direct_domain = path_report(&index, "AlphaShared", "compact_live_zone", 8000)
            .unwrap()
            .into_string();
        assert!(
            direct_domain.contains("AlphaShared::plan") || direct_domain.contains("StickyCache"),
            "expected domain bridge instead of Workspace:\n{direct_domain}"
        );
        assert!(
            !direct_domain.contains("workspace::Workspace"),
            "mega-hub Workspace must not be used as intermediate bridge:\n{direct_domain}"
        );

        // 2. 3-hop domain path (`AlphaShared ← AlphaShared::plan → compact_live_zone → deep_target`)
        //    beats BOTH the 2-hop mega-hub `Workspace` shortcut AND the 2-hop `#[test]` shortcut.
        let three_hop = path_report(&index, "AlphaShared", "deep_target", 8000)
            .unwrap()
            .into_string();
        assert!(three_hop.contains("AlphaShared::plan"), "{three_hop}");
        assert!(three_hop.contains("compact_live_zone"), "{three_hop}");
        assert!(!three_hop.contains("workspace::Workspace"), "{three_hop}");
        assert!(!three_hop.contains("test_shortcut"), "{three_hop}");

        // 3. Domain bridge `Ticket` beats generic utility bridge `Error` (in >= 4).
        let ticket_bridge = path_report(&index, "send_job", "recv_job", 8000)
            .unwrap()
            .into_string();
        assert!(ticket_bridge.contains("ticket::Ticket"), "{ticket_bridge}");
        assert!(!ticket_bridge.contains("err::Error"), "{ticket_bridge}");

        // 4. Graceful fallback to mega-hub `Workspace` when NO non-mega-hub path exists.
        let fallback = path_report(&index, "AlphaShared", "isolated_stats", 8000)
            .unwrap()
            .into_string();
        assert!(
            fallback.contains("workspace::Workspace"),
            "expected graceful fallback via Workspace:\n{fallback}"
        );
        assert!(fallback.contains("isolated_stats"), "{fallback}");

        // 5. Explicit mega-hub endpoint STILL finds direct 1-hop edges cleanly in both directions.
        let to_hub = path_report(&index, "AlphaShared", "Workspace", 8000)
            .unwrap()
            .into_string();
        assert_eq!(to_hub.lines().count(), 2, "{to_hub}");
        assert!(to_hub.contains("→ reference at src/alpha.rs:"), "{to_hub}");
        assert!(to_hub.contains("workspace::Workspace"), "{to_hub}");

        let from_hub = path_report(&index, "Workspace", "AlphaShared", 8000)
            .unwrap()
            .into_string();
        assert_eq!(from_hub.lines().count(), 2, "{from_hub}");
        assert!(
            from_hub.contains("← reference at src/alpha.rs:"),
            "{from_hub}"
        );
        assert!(from_hub.contains("alpha::AlphaShared"), "{from_hub}");
    }

    #[test]
    fn path_expands_file_backed_rust_modules_and_leaves_inline_modules_untouched() {
        let manifest = "[package]\nname = \"pathmod\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod entry;\n",
            "pub mod bridge;\n",
            "pub mod gate;\n",
            "pub mod sink;\n",
            "pub mod parent;\n",
            "pub mod inline_box {\n",
            "    pub fn noop() -> u32 { 1 }\n",
            "}\n",
        );
        let entry = concat!(
            "use crate::bridge::middle;\n",
            "use crate::gate::{self, Decision};\n",
            "use crate::inline_box::noop;\n\n",
            "pub fn run_entry(v: u32) -> bool {\n",
            "    let _ = noop();\n",
            "    middle(v)\n",
            "}\n\n",
            "pub fn direct_caller(v: u32) -> Decision {\n",
            "    gate::evaluate(v)\n",
            "}\n",
        );
        let bridge = concat!(
            "use crate::gate::{self, Decision};\n\n",
            "pub fn middle(v: u32) -> bool {\n",
            "    matches!(gate::evaluate(v), Decision::Allow)\n",
            "}\n",
        );
        let gate = concat!(
            "use crate::sink::persist;\n\n",
            "pub enum Decision { Allow, Deny }\n\n",
            "pub fn evaluate(v: u32) -> Decision {\n",
            "    if persist(v) > 0 { Decision::Allow } else { Decision::Deny }\n",
            "}\n\n",
            "#[cfg(test)]\nmod tests {\n",
            "    #[test]\n",
            "    fn sneaky_test() {\n",
            "        assert!(crate::entry::run_entry(1));\n",
            "    }\n",
            "}\n",
        );
        let sink = "pub fn persist(v: u32) -> u32 { v + 1 }\n";
        let parent_mod = concat!(
            "pub mod child;\n\n",
            "pub fn orchestrate(v: u32) -> u32 {\n",
            "    child::work(v)\n",
            "}\n",
        );
        let parent_child = "pub fn work(v: u32) -> u32 { v * 2 }\n";

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/entry.rs", entry),
            ("src/bridge.rs", bridge),
            ("src/gate.rs", gate),
            ("src/sink.rs", sink),
            ("src/parent/mod.rs", parent_mod),
            ("src/parent/child.rs", parent_child),
        ]);
        let index = Index::open(&workspace).unwrap();

        // 1. Symbol -> file-backed `pub mod`: finds 2-hop production call chain
        //    and avoids the 1-hop `gate::tests::sneaky_test` shortcut.
        let to_mod = path_report(&index, "run_entry", "gate", 8000)
            .unwrap()
            .into_string();
        assert!(to_mod.contains("bridge::middle"), "{to_mod}");
        assert!(
            to_mod
                .contains("gate::evaluate [function] at src/gate.rs:5-7 (in module pathmod::gate)"),
            "{to_mod}"
        );
        assert!(!to_mod.contains("sneaky_test"), "{to_mod}");

        // 2. Equal-hop call + reference into a module prefers the call (`evaluate`) over `Decision`.
        let call_over_ref = path_report(&index, "direct_caller", "gate", 8000)
            .unwrap()
            .into_string();
        assert_eq!(call_over_ref.lines().count(), 2, "{call_over_ref}");
        assert!(
            call_over_ref.contains("→ call at src/entry.rs:11 → pathmod::gate::evaluate"),
            "{call_over_ref}"
        );
        assert!(
            call_over_ref.contains("(in module pathmod::gate)"),
            "{call_over_ref}"
        );

        // 3. File-backed `pub mod` -> symbol.
        let from_mod = path_report(&index, "gate", "persist", 8000)
            .unwrap()
            .into_string();
        assert!(
            from_mod.starts_with(
                "pathmod::gate::evaluate [function] at src/gate.rs:5-7 (in module pathmod::gate)\n"
            ),
            "{from_mod}"
        );
        assert!(
            from_mod.contains("→ call at src/gate.rs:6 → pathmod::sink::persist"),
            "{from_mod}"
        );

        // 4. File-backed `pub mod` -> file-backed `pub mod`.
        let mod_to_mod = path_report(&index, "gate", "sink", 8000)
            .unwrap()
            .into_string();
        assert!(
            mod_to_mod.contains("(in module pathmod::gate)"),
            "{mod_to_mod}"
        );
        assert!(
            mod_to_mod.contains("(in module pathmod::sink)"),
            "{mod_to_mod}"
        );
        assert!(mod_to_mod.contains("gate::evaluate"), "{mod_to_mod}");
        assert!(mod_to_mod.contains("sink::persist"), "{mod_to_mod}");

        // 5. Parent module -> nested submodule excludes trivial 0-hop overlap and
        //    finds the real cross-module call.
        let parent_to_child = path_report(&index, "parent", "parent::child", 8000)
            .unwrap()
            .into_string();
        assert_eq!(parent_to_child.lines().count(), 2, "{parent_to_child}");
        assert!(
            parent_to_child.contains("parent::orchestrate"),
            "{parent_to_child}"
        );
        assert!(
            parent_to_child.contains("parent::child::work"),
            "{parent_to_child}"
        );

        // 6. Same module (`from == to`) returns 0-hop module header cleanly.
        let same_mod = path_report(&index, "gate", "gate", 8000)
            .unwrap()
            .into_string();
        assert_eq!(same_mod, "pathmod::gate [module] at src/lib.rs:3\n");

        // 7. Inline `mod inline_box { ... }` is NOT expanded into its inner `noop` member.
        let inline_err = path_report(&index, "run_entry", "inline_box", 8000)
            .map(Report::into_string)
            .unwrap_err()
            .to_string();
        assert!(
            inline_err.contains("no indexed relationship path found"),
            "{inline_err}"
        );
    }

    #[test]
    fn path_prefers_certain_edges_over_inferred_paths_and_falls_back_to_inferred() {
        let manifest = "[package]\nname = \"pathinf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let src = concat!(
            "pub struct Runner;\n",
            "impl Runner {\n",
            "    pub fn custom_step(&self) -> usize { 1 }\n",
            "    pub fn only_dynamic(&self) -> usize { 2 }\n",
            "}\n\n",
            "pub fn entry<T>(raw: &[T]) -> usize {\n",
            "    let _ = raw.iter().map(|c| c.custom_step()).count();\n",
            "    middle(raw)\n",
            "}\n\n",
            "pub fn middle<T>(raw: &[T]) -> usize {\n",
            "    leaf(raw)\n",
            "}\n\n",
            "pub fn leaf<T>(raw: &[T]) -> usize {\n",
            "    raw.iter().map(|c| c.custom_step()).count()\n",
            "}\n\n",
            "pub fn only_inferred_a<T>(raw: &[T]) -> usize {\n",
            "    raw.iter().map(|c| c.only_dynamic()).count()\n",
            "}\n\n",
            "pub fn only_inferred_b<T>(raw: &[T]) -> usize {\n",
            "    raw.iter().map(|c| c.only_dynamic()).count()\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", src)]);
        let index = Index::open(&workspace).unwrap();

        // Certain 2-hop chain (`entry -> middle -> leaf`) beats equal-hop `possible` shortcut via `custom_step`.
        let certain = path_report(&index, "entry", "leaf", 8000)
            .unwrap()
            .into_string();
        assert!(certain.contains("pathinf::middle"), "{certain}");
        assert!(!certain.contains("custom_step"), "{certain}");
        assert!(!certain.contains("possible "), "{certain}");

        // When only `possible` (inferred) links connect two symbols, `path` still finds them.
        let inferred = path_report(&index, "only_inferred_a", "only_inferred_b", 8000)
            .unwrap()
            .into_string();
        assert!(inferred.contains("possible call"), "{inferred}");
        assert!(inferred.contains("Runner::only_dynamic"), "{inferred}");
    }

    #[test]
    fn query_and_path_traverse_rust_trait_dispatch_and_surface_implementors_and_callers() {
        let manifest = "[package]\nname = \"traitdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod types;\n",
            "pub mod traits;\n",
            "pub mod impls;\n",
            "pub mod dispatch;\n",
            "pub mod callers;\n",
        );
        let types = concat!(
            "pub struct Workspace;\n",
            "pub struct Input { pub n: u32 }\n",
            "pub struct Worker;\n",
            "pub struct FastWorker;\n",
        );
        let traits = concat!(
            "use crate::types::{Input, Workspace};\n\n",
            "pub trait Base {\n",
            "    fn base_op(&self) -> u32;\n",
            "}\n\n",
            "pub trait Scanner: Base {\n",
            "    fn scan(&self, input: &Input, ws: &Workspace) -> u32;\n",
            "    fn describe(&self, input: &Input, ws: &Workspace) -> u32 {\n",
            "        self.scan(input, ws)\n",
            "    }\n",
            "}\n",
        );
        let impls = concat!(
            "use crate::traits::{Base, Scanner};\n",
            "use crate::types::{FastWorker, Input, Worker, Workspace};\n\n",
            "impl Worker {\n",
            "    fn scan_detail(&self, input: &Input) -> u32 {\n",
            "        input.n + 1\n",
            "    }\n",
            "}\n\n",
            "impl Base for Worker {\n",
            "    fn base_op(&self) -> u32 {\n",
            "        7\n",
            "    }\n",
            "}\n\n",
            "impl Scanner for Worker {\n",
            "    fn scan(&self, input: &Input, _ws: &Workspace) -> u32 {\n",
            "        self.scan_detail(input)\n",
            "    }\n",
            "}\n\n",
            "impl Base for FastWorker {\n",
            "    fn base_op(&self) -> u32 {\n",
            "        9\n",
            "    }\n",
            "}\n\n",
            "impl Scanner for FastWorker {\n",
            "    fn scan(&self, input: &Input, _ws: &Workspace) -> u32 {\n",
            "        input.n * 2\n",
            "    }\n",
            "}\n",
        );
        let dispatch = concat!(
            "use crate::traits::Scanner;\n",
            "use crate::types::{Input, Worker, Workspace};\n\n",
            "pub fn via_dyn(s: &dyn Scanner, input: &Input, ws: &Workspace) -> u32 {\n",
            "    s.scan(input, ws) + s.base_op()\n",
            "}\n\n",
            "pub fn via_generic<T: Scanner>(s: &T, input: &Input, ws: &Workspace) -> u32 {\n",
            "    s.scan(input, ws)\n",
            "}\n\n",
            "pub fn direct_worker(w: &Worker, input: &Input, ws: &Workspace) -> u32 {\n",
            "    w.scan(input, ws)\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n",
            "    #[test]\n",
            "    fn test_dyn_and_generic() {\n",
            "        let w = Worker;\n",
            "        let inp = Input { n: 3 };\n",
            "        let ws = Workspace;\n",
            "        assert_eq!(via_dyn(&w, &inp, &ws), 11);\n",
            "        assert_eq!(via_generic(&w, &inp, &ws), 4);\n",
            "    }\n",
            "}\n",
        );
        // Make `Workspace` a genuine mega-hub (>64 incoming references).
        let mut callers = String::from("use crate::types::Workspace;\n");
        for i in 0..70 {
            callers.push_str(&format!("pub fn hub_user_{i}(_ws: &Workspace) {{}}\n"));
        }

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/types.rs", types),
            ("src/traits.rs", traits),
            ("src/impls.rs", impls),
            ("src/dispatch.rs", dispatch),
            ("src/callers.rs", &callers),
        ]);
        let index = Index::open(&workspace).unwrap();

        // 1. `query Scanner` surfaces cross-file implementing types AND concrete dispatch methods.
        let trait_all = query_report(&index, "Scanner", "all", 8000)
            .unwrap()
            .into_string();
        assert!(
            trait_all.contains("implemented by traitdemo::types::Worker [struct] at src/types.rs:"),
            "{trait_all}"
        );
        assert!(
            trait_all
                .contains("implemented by traitdemo::types::FastWorker [struct] at src/types.rs:"),
            "{trait_all}"
        );
        assert!(
            trait_all.contains(
                "possible dispatch → traitdemo::impls::Worker::scan [method] at src/impls.rs:"
            ) && trait_all.contains("(for Scanner::scan)"),
            "{trait_all}"
        );
        assert!(
            trait_all.contains(
                "possible dispatch → traitdemo::impls::FastWorker::scan [method] at src/impls.rs:"
            ),
            "{trait_all}"
        );
        assert!(
            trait_all.contains("reference → traitdemo::traits::Base [trait]"),
            "{trait_all}"
        );
        assert!(trait_all.contains("test_dyn_and_generic"), "{trait_all}");

        // `query Scanner --view callers` surfaces `&dyn Scanner` and `<T: Scanner>` callers.
        let trait_callers = query_report(&index, "Scanner", "callers", 8000)
            .unwrap()
            .into_string();
        assert!(
            trait_callers.contains(
                "call from traitdemo::dispatch::via_dyn at src/dispatch.rs:5 (via Scanner::scan)"
            ),
            "{trait_callers}"
        );
        assert!(
            trait_callers
                .contains("call from traitdemo::dispatch::via_generic at src/dispatch.rs:9 (via Scanner::scan)"),
            "{trait_callers}"
        );

        // `query Scanner --exclude src/impls.rs` honors exclusions cleanly.
        let excl = Exclude::new(&workspace.root, &["src/impls.rs"]).unwrap();
        let excluded = query_report_with_files(&index, "Scanner", "all", 8000, &excl)
            .unwrap()
            .0
            .into_string();
        assert!(!excluded.contains("src/impls.rs"), "{excluded}");

        // 2. `query Scanner::scan` labels outgoing trait-dispatch edges as `possible dispatch →`.
        let trait_method = query_report(&index, "Scanner::scan", "all", 8000)
            .unwrap()
            .into_string();
        assert!(
            trait_method.contains("possible dispatch → traitdemo::impls::Worker::scan"),
            "{trait_method}"
        );
        assert!(
            trait_method.contains("possible dispatch → traitdemo::impls::FastWorker::scan"),
            "{trait_method}"
        );

        // 3. `query Worker::scan` shows parent trait method + direct caller + `&dyn`/`<T:>` dispatch callers.
        let impl_all = query_report(&index, "Worker::scan", "all", 8000)
            .unwrap()
            .into_string();
        assert!(
            impl_all
                .contains("implements traitdemo::traits::Scanner::scan [method] at src/traits.rs:"),
            "{impl_all}"
        );
        assert!(
            impl_all.contains("call from traitdemo::dispatch::direct_worker at src/dispatch.rs:13"),
            "{impl_all}"
        );
        assert!(
            impl_all.contains(
                "possible dispatch call from traitdemo::dispatch::via_dyn at src/dispatch.rs:5 (via Scanner::scan)"
            ),
            "{impl_all}"
        );
        assert!(
            impl_all.contains(
                "possible dispatch call from traitdemo::dispatch::via_generic at src/dispatch.rs:9 (via Scanner::scan)"
            ),
            "{impl_all}"
        );
        assert!(
            !impl_all.contains("possible call from traitdemo::traits::Scanner::scan"),
            "must not duplicate raw dispatch edge alongside `implements`:\n{impl_all}"
        );
        let impl_callers = query_report(&index, "Worker::scan", "callers", 8000)
            .unwrap()
            .into_string();
        assert!(
            impl_callers.contains("implements traitdemo::traits::Scanner::scan")
                && impl_callers.contains("via_dyn")
                && impl_callers.contains("via_generic")
                && impl_callers.contains("direct_worker"),
            "{impl_callers}"
        );

        // 4. `path` traverses Rust trait dispatch cleanly without detouring via shared `Input` or mega-hub `Workspace`.
        let dyn_to_impl = path_report(&index, "via_dyn", "Worker::scan", 8000)
            .unwrap()
            .into_string();
        assert!(
            dyn_to_impl.contains("→ call at src/dispatch.rs:5 → traitdemo::traits::Scanner::scan"),
            "{dyn_to_impl}"
        );
        assert!(
            dyn_to_impl.contains("→ possible dispatch at src/impls.rs:")
                && dyn_to_impl.contains("traitdemo::impls::Worker::scan"),
            "{dyn_to_impl}"
        );
        assert!(
            !dyn_to_impl.contains("types::Input") && !dyn_to_impl.contains("types::Workspace"),
            "must not detour through shared param Input or mega-hub Workspace:\n{dyn_to_impl}"
        );

        // Generic `<T: Scanner>` -> concrete impl -> private helper.
        let gen_to_detail = path_report(&index, "via_generic", "Worker::scan_detail", 8000)
            .unwrap()
            .into_string();
        assert!(
            gen_to_detail.contains("traits::Scanner::scan"),
            "{gen_to_detail}"
        );
        assert!(
            gen_to_detail.contains("possible dispatch"),
            "{gen_to_detail}"
        );
        assert!(
            gen_to_detail.contains("impls::Worker::scan"),
            "{gen_to_detail}"
        );
        assert!(
            gen_to_detail.contains("impls::Worker::scan_detail"),
            "{gen_to_detail}"
        );
        assert!(
            !gen_to_detail.contains("types::Input") && !gen_to_detail.contains("types::Workspace"),
            "{gen_to_detail}"
        );

        // Reverse direction (`Worker::scan` -> `via_dyn`).
        let impl_to_dyn = path_report(&index, "Worker::scan", "via_dyn", 8000)
            .unwrap()
            .into_string();
        assert!(
            impl_to_dyn.contains("← possible dispatch")
                && impl_to_dyn.contains("traits::Scanner::scan")
                && impl_to_dyn.contains("← call")
                && impl_to_dyn.contains("dispatch::via_dyn"),
            "{impl_to_dyn}"
        );

        // Supertrait dispatch (`via_dyn` -> `Base::base_op` -> `Worker::base_op`).
        let supertrait_path = path_report(&index, "via_dyn", "Worker::base_op", 8000)
            .unwrap()
            .into_string();
        assert!(
            supertrait_path.contains("traits::Base::base_op")
                && supertrait_path.contains("possible dispatch")
                && supertrait_path.contains("impls::Worker::base_op"),
            "{supertrait_path}"
        );

        // Trait endpoint to concrete impl method (`Scanner` -> `Worker::scan`) expands via `Scanner::scan`.
        let trait_to_impl = path_report(&index, "Scanner", "Worker::scan", 8000)
            .unwrap()
            .into_string();
        assert!(
            trait_to_impl.starts_with(
                "traitdemo::traits::Scanner::scan [method] at src/traits.rs:8 (in trait traitdemo::traits::Scanner)\n"
            ),
            "{trait_to_impl}"
        );
        assert!(
            trait_to_impl.contains("→ possible dispatch") && trait_to_impl.contains("Worker::scan"),
            "{trait_to_impl}"
        );

        // Direct trait reference (`via_dyn` -> `Scanner`) stays exact 1-hop without unnecessary expansion.
        let direct_trait = path_report(&index, "via_dyn", "Scanner", 8000)
            .unwrap()
            .into_string();
        assert_eq!(direct_trait.lines().count(), 2, "{direct_trait}");
        assert!(
            direct_trait
                .contains("→ reference at src/dispatch.rs:4 → traitdemo::traits::Scanner [trait]")
                && !direct_trait.contains("(in trait"),
            "{direct_trait}"
        );
    }

    #[test]
    fn path_traverses_openapi_backend_sql_and_rust_trait_stack_avoiding_megahubs() {
        let manifest = "[package]\nname = \"fullstack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let openapi_orders = concat!(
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
        );
        let openapi_invoices = concat!(
            "openapi: 3.0.3\n",
            "paths:\n",
            "  /api/v2/invoices/{id}:\n",
            "    get:\n",
            "      operationId: getInvoice\n",
            "      responses:\n",
            "        '200':\n",
            "          description: ok\n",
        );
        let sql_schema = concat!(
            "CREATE TABLE purchase_orders (\n",
            "  order_id INTEGER PRIMARY KEY\n",
            ");\n\n",
            "CREATE TABLE invoice_records (\n",
            "  invoice_id INTEGER PRIMARY KEY\n",
            ");\n",
        );
        let py_backend = concat!(
            "from fastapi import APIRouter\n\n",
            "router = APIRouter(prefix=\"/api/v1\")\n\n",
            "@router.get(\"/orders/{order_id}\")\n",
            "def get_order_handler(order_id: str):\n",
            "    return db.execute(\"SELECT order_id FROM purchase_orders WHERE order_id = %s\", (order_id,))\n",
        );
        let ts_frontend = concat!(
            "export async function fetchOrder(id: string) {\n",
            "  return fetch(`/api/v1/orders/${id}`);\n",
            "}\n",
        );
        let proto_invoices = concat!(
            "syntax = \"proto3\";\n",
            "package billing;\n",
            "message InvoiceRecord {\n",
            "  string invoice_id = 1;\n",
            "}\n",
        );
        let mut rust_callers = String::from("use crate::Workspace;\n");
        for i in 0..70 {
            rust_callers.push_str(&format!("pub fn ws_user_{i}(_ws: &Workspace) {{}}\n"));
        }
        let rust_lib = concat!(
            "pub mod callers;\n",
            "pub struct Workspace;\n",
            "pub trait InvoiceRepo {\n",
            "    fn load_invoice(&self, ws: &Workspace) -> pb::InvoiceRecord;\n",
            "}\n",
            "pub struct PgInvoiceRepo;\n",
            "impl PgInvoiceRepo {\n",
            "    fn fetch_record(&self, _ws: &Workspace) -> pb::InvoiceRecord {\n",
            "        pb::InvoiceRecord { invoice_id: String::new() }\n",
            "    }\n",
            "}\n",
            "impl InvoiceRepo for PgInvoiceRepo {\n",
            "    fn load_invoice(&self, ws: &Workspace) -> pb::InvoiceRecord {\n",
            "        self.fetch_record(ws)\n",
            "    }\n",
            "}\n",
            "pub fn get_invoice_handler(repo: &dyn InvoiceRepo, ws: &Workspace) -> pb::InvoiceRecord {\n",
            "    repo.load_invoice(ws)\n",
            "}\n",
            "pub fn mount_routes() {\n",
            "    let _r = Router::new().route(\"/api/v2/invoices/:id\", get(get_invoice_handler));\n",
            "}\n",
        );

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", rust_lib),
            ("src/callers.rs", &rust_callers),
            ("api/orders.yaml", openapi_orders),
            ("api/invoices.yaml", openapi_invoices),
            ("proto/invoices.proto", proto_invoices),
            ("db/schema.sql", sql_schema),
            ("backend/orders.py", py_backend),
            ("web/orders.ts", ts_frontend),
        ]);
        let index = Index::open(&workspace).unwrap();

        // OpenAPI -> Python backend -> SQL table.
        if justless_syntax::polyglot::Grammar::Python.is_available()
            && justless_syntax::polyglot::Grammar::Sql.is_available()
        {
            let oa_to_sql = path_report(&index, "getOrder", "purchase_orders", 8000)
                .unwrap()
                .into_string();
            assert!(
                oa_to_sql.contains("api/orders.yaml::getOrder"),
                "{oa_to_sql}"
            );
            assert!(
                oa_to_sql.contains("HTTP route")
                    && oa_to_sql.contains("backend/orders.py::get_order_handler"),
                "{oa_to_sql}"
            );
            assert!(
                oa_to_sql.contains("SQL relation")
                    && oa_to_sql.contains("db/schema.sql::purchase_orders"),
                "{oa_to_sql}"
            );

            if justless_syntax::polyglot::Grammar::TypeScript.is_available() {
                let web_to_sql = path_report(&index, "fetchOrder", "purchase_orders", 8000)
                    .unwrap()
                    .into_string();
                assert!(
                    web_to_sql.contains("web/orders.ts::fetchOrder")
                        && web_to_sql.contains("backend/orders.py::get_order_handler")
                        && web_to_sql.contains("db/schema.sql::purchase_orders"),
                    "{web_to_sql}"
                );
            }
        }

        // Full cross-layer stack: OpenAPI -> Rust Axum handler -> Trait dispatch -> Impl -> Protobuf,
        // without detouring via mega-hub `Workspace`.
        let full_stack = path_report(&index, "getInvoice", "PgInvoiceRepo::fetch_record", 8000)
            .unwrap()
            .into_string();
        assert!(
            full_stack.contains("api/invoices.yaml::getInvoice"),
            "{full_stack}"
        );
        assert!(
            full_stack.contains("HTTP route") && full_stack.contains("get_invoice_handler"),
            "{full_stack}"
        );
        assert!(
            full_stack.contains("InvoiceRepo::load_invoice")
                && full_stack.contains("possible dispatch")
                && full_stack.contains("PgInvoiceRepo::load_invoice")
                && full_stack.contains("PgInvoiceRepo::fetch_record"),
            "{full_stack}"
        );
        assert!(
            !full_stack.contains("fullstack::Workspace"),
            "must avoid mega-hub Workspace:\n{full_stack}"
        );

        let oa_to_proto = path_report(&index, "getInvoice", "InvoiceRecord", 8000)
            .unwrap()
            .into_string();
        assert!(
            oa_to_proto.contains("api/invoices.yaml::getInvoice")
                && oa_to_proto.contains("get_invoice_handler")
                && oa_to_proto.contains("proto/invoices.proto::InvoiceRecord"),
            "{oa_to_proto}"
        );
        assert!(
            !oa_to_proto.contains("fullstack::Workspace"),
            "must avoid mega-hub Workspace:\n{oa_to_proto}"
        );
    }

    #[test]
    fn cpp_and_c_query_and_path_bridge_header_declarations_to_out_of_line_impls() {
        if !justless_syntax::polyglot::Grammar::Cpp.is_available()
            || !justless_syntax::polyglot::Grammar::C.is_available()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write(
            "cpp/order.hpp",
            concat!(
                "#pragma once\n",
                "class OrderService {\n",
                "public:\n",
                "  void create();\n",
                "  void validate();\n",
                "};\n",
            ),
        );
        write(
            "cpp/order.cpp",
            concat!(
                "#include \"order.hpp\"\n\n",
                "void OrderService::validate() {}\n",
                "void OrderService::create() {\n",
                "  this->validate();\n",
                "}\n",
            ),
        );
        write(
            "cpp/main.cpp",
            concat!(
                "#include <memory>\n",
                "#include \"order.hpp\"\n\n",
                "int main() {\n",
                "  std::unique_ptr<OrderService> svc = std::make_unique<OrderService>();\n",
                "  svc->create();\n",
                "  return 0;\n",
                "}\n",
            ),
        );
        write("c/api.h", "int compute_tax(int cents);\n");
        write(
            "c/api.c",
            concat!(
                "#include \"api.h\"\n",
                "static int round_half(int cents) { return (cents + 5) / 10; }\n",
                "int compute_tax(int cents) { return round_half(cents); }\n",
            ),
        );
        write(
            "c/main.c",
            concat!(
                "#include \"api.h\"\n",
                "int run_billing(int cents) { return compute_tax(cents); }\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let workspace = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&workspace).unwrap();
        let warm = Index::open(&workspace).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            // `path main OrderService::validate` bridges cleanly across `.hpp` <-> `.cpp`.
            let cpp_path = path_report(index, "main", "OrderService::validate", 4096)
                .unwrap()
                .into_string();
            assert!(
                cpp_path.contains("cpp/main.cpp::main")
                    && cpp_path.contains("cpp/order.hpp::OrderService::create")
                    && cpp_path.contains("→ implementation at cpp/order.cpp:")
                    && cpp_path.contains("cpp/order.cpp::OrderService::create")
                    && cpp_path.contains("cpp/order.hpp::OrderService::validate")
                    && cpp_path.contains("cpp/order.cpp::OrderService::validate"),
                "{label}: unexpected C++ path:\n{cpp_path}"
            );
            assert!(
                !cpp_path.contains("possible "),
                "{label}: C++ header-impl path should be certain:\n{cpp_path}"
            );

            // `query OrderService::create` connects header callers and out-of-line callees.
            let q_create = query_report(index, "OrderService::create", "all", 4096)
                .unwrap()
                .into_string();
            assert!(
                q_create.contains("cpp/order.cpp::OrderService::create")
                    && q_create.contains("implementation from cpp/order.hpp::OrderService::create")
                    && q_create.contains("call from cpp/main.cpp::main")
                    && q_create.contains("cpp/order.hpp::OrderService::validate"),
                "{label}: unexpected query OrderService::create:\n{q_create}"
            );

            // Explicit header query shows both caller and `implementation → .cpp`.
            let q_hdr = query_report(index, "cpp/order.hpp::OrderService::create", "all", 4096)
                .unwrap()
                .into_string();
            assert!(
                q_hdr.contains("cpp/main.cpp::main")
                    && q_hdr.contains("implementation → cpp/order.cpp::OrderService::create"),
                "{label}: unexpected header query:\n{q_hdr}"
            );

            // C `.h` <-> `.c` path & query parity.
            let c_path = path_report(index, "run_billing", "round_half", 4096)
                .unwrap()
                .into_string();
            assert!(
                c_path.contains("c/main.c::run_billing")
                    && c_path.contains("c/api.h::compute_tax")
                    && c_path.contains("→ implementation at c/api.c:")
                    && c_path.contains("c/api.c::compute_tax")
                    && c_path.contains("c/api.c::round_half"),
                "{label}: unexpected C path:\n{c_path}"
            );
            let q_tax = query_report(index, "compute_tax", "all", 4096)
                .unwrap()
                .into_string();
            assert!(
                q_tax.contains("c/api.c::compute_tax")
                    && q_tax.contains("call from c/main.c::run_billing")
                    && q_tax.contains("c/api.c::round_half"),
                "{label}: unexpected C query compute_tax:\n{q_tax}"
            );
        }
    }

    #[test]
    fn query_and_path_nextjs_sveltekit_orm_sql_and_cpp_template_nested_ns() {
        use justless_syntax::polyglot::Grammar;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        if Grammar::TypeScript.is_available() && Grammar::Sql.is_available() {
            write(
                "db/schema.sql",
                "CREATE TABLE purchase_orders (id INT PRIMARY KEY, total INT);\n",
            );
            write(
                "spec/openapi.yaml",
                concat!(
                    "openapi: 3.0.3\n",
                    "paths:\n",
                    "  /api/orders/{id}:\n",
                    "    get:\n",
                    "      operationId: getOrder\n",
                    "      responses:\n",
                    "        '200':\n",
                    "          description: ok\n",
                ),
            );
            write(
                "src/repo/orders.ts",
                concat!(
                    "export function selectOrder(db: any, id: string) {\n",
                    "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                    "}\n",
                ),
            );
            write(
                "src/app/api/orders/[id]/route.ts",
                concat!(
                    "import { selectOrder } from '../../../../repo/orders';\n",
                    "export async function GET(req: Request) {\n",
                    "  return Response.json(selectOrder(null, '1'));\n",
                    "}\n",
                ),
            );
            write(
                "src/routes/api/items/[id]/+server.ts",
                concat!(
                    "export async function POST() {\n",
                    "  return Response.json({});\n",
                    "}\n",
                ),
            );
            write(
                "src/web/orders.ts",
                concat!(
                    "export function fetchOrder() {\n",
                    "  return fetch('/api/orders/42');\n",
                    "}\n",
                    "export function saveItem() {\n",
                    "  return ky.post('/api/items/7', { json: {} });\n",
                    "}\n",
                ),
            );
            write(
                "tests/orders.test.ts",
                concat!(
                    "import { fetchOrder } from '../src/web/orders';\n",
                    "it('loads order via nextjs route', () => {\n",
                    "  return fetchOrder();\n",
                    "});\n",
                ),
            );
        }
        if Grammar::Cpp.is_available() {
            write(
                "cpp/repo.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace a::b {\n",
                    "template <typename T>\n",
                    "class Repo {\n",
                    "public:\n",
                    "  void save(const T& item);\n",
                    "  void validate(const T& item);\n",
                    "};\n",
                    "}\n",
                ),
            );
            write(
                "cpp/repo.cpp",
                concat!(
                    "#include \"repo.hpp\"\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::validate(const T& item) {}\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::save(const T& item) {\n",
                    "  this->validate(item);\n",
                    "}\n",
                ),
            );
            write(
                "cpp/main.cpp",
                concat!(
                    "#include \"repo.hpp\"\n",
                    "struct Order {};\n",
                    "int main() {\n",
                    "  a::b::Repo<Order> repo;\n",
                    "  Order o;\n",
                    "  repo.save(o);\n",
                    "  return 0;\n",
                    "}\n",
                ),
            );
        }

        let ws = Workspace::discover(Some(&dir.path().canonicalize().unwrap())).unwrap();
        let index = Index::open(&ws).unwrap();

        if Grammar::TypeScript.is_available() && Grammar::Sql.is_available() {
            // `query --view callers` on Next.js GET surfaces HTTP route caller `fetchOrder`.
            let q_callers = query_report(
                &index,
                "src/app/api/orders/[id]/route.ts::GET",
                "callers",
                4096,
            )
            .unwrap()
            .into_string();
            assert!(
                q_callers.contains("HTTP route from src/web/orders.ts::fetchOrder"),
                "query --view callers missed HTTP caller:\n{q_callers}"
            );

            // `query` on Next.js GET surfaces OpenAPI endpoint + related test.
            let q_all = query_report(&index, "src/app/api/orders/[id]/route.ts::GET", "all", 4096)
                .unwrap()
                .into_string();
            assert!(
                q_all.contains("spec/openapi.yaml::getOrder")
                    && q_all.contains("\"loads order via nextjs route\""),
                "query Next.js GET missed OpenAPI link or related test:\n{q_all}"
            );

            // `path` spans frontend -> Next.js GET -> Kysely repo -> SQL table.
            let web_to_sql = path_report(&index, "fetchOrder", "purchase_orders", 4096)
                .unwrap()
                .into_string();
            assert!(
                web_to_sql.contains("src/web/orders.ts::fetchOrder")
                    && web_to_sql.contains("src/app/api/orders/[id]/route.ts::GET")
                    && web_to_sql.contains("src/repo/orders.ts::selectOrder")
                    && web_to_sql.contains("SQL relation")
                    && web_to_sql.contains("db/schema.sql::purchase_orders"),
                "unexpected frontend -> Next.js -> ORM -> SQL path:\n{web_to_sql}"
            );

            // `query` on SvelteKit POST surfaces `ky.post` caller.
            let q_sk = query_report(
                &index,
                "src/routes/api/items/[id]/+server.ts::POST",
                "callers",
                4096,
            )
            .unwrap()
            .into_string();
            assert!(
                q_sk.contains("HTTP route from src/web/orders.ts::saveItem"),
                "SvelteKit POST callers missed ky.post caller:\n{q_sk}"
            );
        }

        if Grammar::Cpp.is_available() {
            let cpp_path = path_report(&index, "main", "a::b::Repo::validate", 4096)
                .unwrap()
                .into_string();
            assert!(
                cpp_path.contains("cpp/main.cpp::main")
                    && cpp_path.contains("cpp/repo.hpp::Repo::save")
                    && cpp_path.contains("→ implementation at cpp/repo.cpp:")
                    && cpp_path.contains("cpp/repo.cpp::a::b::Repo::save")
                    && cpp_path.contains("cpp/repo.hpp::Repo::validate")
                    && cpp_path.contains("cpp/repo.cpp::a::b::Repo::validate")
                    && !cpp_path.contains("possible "),
                "unexpected C++ templated nested-ns path:\n{cpp_path}"
            );
            let q_save = query_report(&index, "a::b::Repo::save", "all", 4096)
                .unwrap()
                .into_string();
            assert!(
                q_save.contains("implementation from cpp/repo.hpp::Repo::save")
                    && q_save.contains("call from cpp/main.cpp::main"),
                "query C++ templated impl missed header callers:\n{q_save}"
            );
        }
    }
}
