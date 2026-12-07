//! Parsed source-file snapshots, progressive outlines, exact byte spans and
//! revision hashes.
//!
//! Lives in the syntax layer (alongside `rust_syntax`, `polyglot`,
//! `config_outline` and `syntax_check`) so code-graph, affected-test and
//! outline consumers do not depend on `source` edit/rename workflows.
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::polyglot::{Grammar, Parsers};
pub use justless_core::text::revision_for;
use justless_core::workspace::Workspace;

pub struct Entry {
    pub name: String,
    pub kind: String,
    pub bytes: Range<usize>,
    /// Where the outline signature starts, after Rust attributes and docs and
    /// after TypeScript member decorators.
    pub signature_start: usize,
    pub header_end: usize,
}

pub struct Snapshot {
    pub text: String,
    pub revision: String,
    pub lines: Vec<usize>,
    pub entries: Vec<Entry>,
    /// Why the language parser produced no entries, such as a Rust syntax error.
    pub parse_error: Option<String>,
    /// Whether this snapshot was indexed as a Rust source file.
    pub is_rust: bool,
    /// Whether this snapshot was indexed as a Markdown source file.
    pub is_markdown: bool,
    /// Whether this snapshot was indexed as a Jupyter notebook (`.ipynb`).
    pub is_notebook: bool,
    /// Tree-sitter grammar used when indexed as a polyglot source file.
    pub grammar: Option<Grammar>,
}

impl Snapshot {
    pub fn open(ws: &Workspace, file: &str) -> Result<Self> {
        let path = ws.source_path(file)?;
        let cap = ws.settings()?.max_file_bytes;
        // Check the size before decoding: the cap can split a multibyte character.
        let mut bytes = Vec::new();
        justless_core::text::open_regular(&path)?
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= cap, "file exceeds max_file_bytes");
        let text = String::from_utf8(bytes).context("expected UTF-8 source")?;
        ensure!(!text.contains('\0'), "expected a text file");
        Ok(Self::from_text(file, text))
    }

    /// An outline of `text` as if it were `file`, for source that is not on disk,
    /// such as the committed version of a changed file.
    pub fn from_text(file: &str, text: String) -> Self {
        let mut lines = vec![0];
        lines.extend(
            text.match_indices('\n')
                .map(|(i, _)| i + 1)
                .filter(|i| *i < text.len()),
        );
        let revision = revision_for(file, text.as_bytes());
        Self {
            text,
            revision,
            lines,
            entries: Vec::new(),
            parse_error: None,
            is_rust: false,
            is_markdown: false,
            is_notebook: false,
            grammar: None,
        }
    }

    /// Indexed symbols as (name, kind, first line, last line), lines 1-based.
    pub fn symbols(&self) -> Vec<(String, String, usize, usize)> {
        self.entries
            .iter()
            .map(|entry| {
                let last = entry.bytes.end.saturating_sub(1).max(entry.bytes.start);
                (
                    entry.name.clone(),
                    entry.kind.clone(),
                    self.line(entry.bytes.start),
                    self.line(last),
                )
            })
            .collect()
    }

    /// The number of lines, counting a final line without a newline.
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn line_window(&self, first: usize, last: usize) -> Option<(usize, Range<usize>)> {
        let start = *self.lines.get(first.checked_sub(1)?)?;
        let last = last.min(self.lines.len());
        let end = self.lines.get(last).copied().unwrap_or(self.text.len());
        (start < end).then_some((last, start..end))
    }

    pub fn line(&self, offset: usize) -> usize {
        self.lines.partition_point(|&start| start <= offset)
    }

    /// Whether `span` covers every non-whitespace byte on its first and last
    /// lines, so recording it by line range never hides a sibling declaration
    /// sharing the same line.
    pub fn is_full_lines(&self, span: &Range<usize>) -> bool {
        if span.is_empty() {
            return false;
        }
        let first = self.line(span.start);
        let last = self.line(span.end.saturating_sub(1).max(span.start));
        let line_start = self.lines[first - 1];
        let line_end = self.lines.get(last).copied().unwrap_or(self.text.len());
        self.text[line_start..span.start].trim().is_empty()
            && self.text[span.end..line_end].trim().is_empty()
    }

    /// The start of `offset`'s line when only indentation precedes it, so a
    /// symbol insertion goes before the whole line.
    pub fn line_aligned_start(&self, offset: usize) -> usize {
        let start = self.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        if self.text[start..offset].trim().is_empty() {
            start
        } else {
            offset
        }
    }

    /// Just past the line ending after `offset` when only whitespace follows
    /// it on that line, so a symbol insertion goes after the whole line.
    pub fn line_aligned_end(&self, offset: usize) -> usize {
        if offset == 0 || self.text.as_bytes()[offset - 1] == b'\n' {
            return offset;
        }
        let rest = &self.text[offset..];
        let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
        if rest[..end].trim().is_empty() {
            offset + end
        } else {
            offset
        }
    }

    pub fn index(&mut self, file: &str) -> Result<()> {
        let mut imports = Vec::new();
        let mut tried_sections = false;
        self.is_rust = file.ends_with(".rs");
        if self.is_rust {
            // syn parses whole files, so one syntax error leaves no symbols.
            match crate::rust_syntax::parse(&self.text) {
                Err(error) => {
                    self.parse_error = Some(format!(
                        "Rust parse failed at line {}: {error}",
                        error.span().start().line
                    ));
                }
                Ok(facts) => {
                    imports = facts.use_ranges;
                    for symbol in facts.symbols {
                        let Some(fragment) = self.text.get(symbol.bytes.clone()) else {
                            continue;
                        };
                        let (start, end) = rust_header(fragment);
                        self.entries.push(Entry {
                            name: symbol.path.join("::"),
                            kind: symbol.kind,
                            signature_start: symbol.bytes.start + start,
                            header_end: symbol.bytes.start + end,
                            bytes: symbol.bytes,
                        });
                    }
                }
            }
        } else if prefers_hcl_config_outline(file) {
            self.sections(file);
            tried_sections = true;
        } else if let Some(grammar) = Grammar::detect(file, &self.text) {
            self.grammar = Some(grammar);
            let facts = Parsers::default().parse(grammar, &self.text)?;
            imports = facts.import_ranges;
            for def in facts.definitions {
                self.entries.push(Entry {
                    name: def.path,
                    kind: def.kind,
                    signature_start: def.signature_start,
                    bytes: def.bytes,
                    header_end: def.header_end,
                });
            }
        }
        if self.entries.is_empty() && !tried_sections {
            self.sections(file);
        }
        let needs_pages = self.entries.is_empty();
        for bytes in imports {
            self.entries.push(Entry {
                name: "import".into(),
                kind: "import".into(),
                signature_start: bytes.start,
                header_end: bytes.end,
                bytes,
            });
        }
        if needs_pages {
            let keys = justless_core::redact::private_key_lines(self.text.lines());
            for (page, chunk) in self.lines.chunks(80).enumerate() {
                let begin = chunk[0];
                let end = self
                    .lines
                    .get((page + 1) * 80)
                    .copied()
                    .unwrap_or(self.text.len());
                let first_line_end = self.lines.get(page * 80 + 1).copied().unwrap_or(end);
                // A page's first line is its label, unless it could show a credential.
                let label = self.text.get(begin..first_line_end).unwrap_or_default();
                let in_key = keys.get(page * 80) == Some(&true);
                let header_end = if in_key || crate::config_outline::line_may_show_credential(label)
                {
                    begin
                } else {
                    first_line_end
                };
                self.entries.push(Entry {
                    name: format!("lines-{}", page * 80 + 1),
                    kind: "text".into(),
                    signature_start: begin,
                    bytes: begin..end,
                    header_end,
                });
            }
        }
        self.entries
            .sort_by_key(|e| (e.bytes.start, std::cmp::Reverse(e.bytes.end)));
        Ok(())
    }

    fn sections(&mut self, file: &str) {
        // Where a 0-based line starts, or the end of the text past the last line.
        let offset = |line: usize| self.lines.get(line).copied().unwrap_or(self.text.len());
        let ext = Path::new(file)
            .extension()
            .and_then(|x| x.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("md" | "markdown" | "mdx")) {
            self.is_markdown = true;
            let lines: Vec<&str> = (0..self.lines.len())
                .map(|line| {
                    let text = &self.text[offset(line)..offset(line + 1)];
                    text.strip_suffix('\n').unwrap_or(text)
                })
                .collect();
            let entries: Vec<Entry> = justless_core::markdown::outline_blocks(&lines)
                .into_iter()
                .map(|block| Entry {
                    name: block.name,
                    kind: block.kind.as_str().into(),
                    signature_start: offset(block.first),
                    bytes: offset(block.first)..offset(block.end),
                    header_end: offset(block.header_last + 1),
                })
                .collect();
            self.entries.extend(entries);
            return;
        }
        if ext.as_deref() == Some("ipynb") {
            let entries = notebook_entries(&self.text);
            if !entries.is_empty() {
                self.is_notebook = true;
                self.entries.extend(entries);
                return;
            }
        }
        let entries: Vec<Entry> = crate::config_outline::sections(file, &self.text, &self.lines)
            .into_iter()
            .map(|section| Entry {
                name: section.name,
                kind: section.kind.into(),
                signature_start: section.signature_start,
                bytes: section.bytes,
                header_end: section.header_end,
            })
            .collect();
        self.entries.extend(entries);
    }

    fn reference(&self, index: usize) -> String {
        format!("{}#{}", self.revision, index + 1)
    }

    fn resolve_entry_range(&self, first: usize, last: usize) -> Result<Range<usize>> {
        ensure!(first >= 1, "entry IDs start at 1");
        ensure!(
            first <= last && last <= self.entries.len(),
            "outline entry range outside file"
        );
        let start = self.entries[first - 1].bytes.start;
        let end = self.entries[first - 1..last]
            .iter()
            .map(|entry| entry.bytes.end)
            .max()
            .unwrap_or(start);
        Ok(start..end)
    }

    pub fn resolve(
        &self,
        selector: &str,
        revision: Option<&str>,
        guarded: bool,
    ) -> Result<Range<usize>> {
        let (embedded, target) = split_selector(selector);
        for supplied in [embedded, revision].into_iter().flatten() {
            ensure!(
                supplied == self.revision,
                "stale revision for this file; read a fresh outline"
            );
        }
        ensure!(
            !guarded || embedded.is_some() || revision.is_some(),
            "editing requires a revision-bound reference or --revision"
        );
        if selector.contains('#') {
            if let Ok(id) = target.parse::<usize>() {
                return self
                    .entries
                    .get(id.checked_sub(1).context("entry IDs start at 1")?)
                    .map(|entry| entry.bytes.clone())
                    .context("unknown outline entry");
            }
            if let Some((first, last)) = entry_range(target) {
                return self.resolve_entry_range(first, last);
            }
        }
        if let Some(range) = line_range(target) {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            let start = first.parse::<usize>()?;
            let end = last.trim_start_matches('L').parse::<usize>()?;
            ensure!(
                start >= 1 && start <= end && end <= self.lines.len(),
                "line range outside file"
            );
            return Ok(
                self.lines[start - 1]..self.lines.get(end).copied().unwrap_or(self.text.len())
            );
        }
        let mut matching = self.entries.iter().enumerate().filter(|(_, entry)| {
            entry.name == target || entry.name.rsplit("::").next() == Some(target)
        });
        let Some((id, entry)) = matching.next() else {
            match &self.parse_error {
                Some(error) => bail!("unknown symbol; {error}, so select a line range instead"),
                None => bail!("unknown symbol or selector"),
            }
        };
        if let Some((other, _)) = matching.next() {
            bail!(
                "ambiguous symbol; select an outline reference such as {} or {}",
                self.reference(id),
                self.reference(other)
            );
        }
        Ok(entry.bytes.clone())
    }

    pub fn resolve_span(
        &self,
        selector: &str,
        revision: Option<&str>,
        order: usize,
    ) -> Result<ResolvedSpan> {
        let span = self.resolve(selector, revision, false)?;
        let first = self.line(span.start);
        let last = self.line(span.end.saturating_sub(1).max(span.start));
        let (_, target) = split_selector(selector);
        let (id_label, anchor) = if selector.contains('#')
            && let Some((a, b)) = entry_range(target)
        {
            if a == b {
                (Some(format!("#{a}")), self.reference(a - 1))
            } else {
                (
                    Some(format!("#{a}..#{b}")),
                    format!("{}#{a}..#{b}", self.revision),
                )
            }
        } else if let Some(index) = self.entries.iter().position(|entry| entry.bytes == span) {
            (Some(format!("#{}", index + 1)), self.reference(index))
        } else {
            (None, format!("{}#L{first}-{last}", self.revision))
        };
        Ok(ResolvedSpan {
            order,
            span,
            first,
            last,
            id_label,
            anchor,
        })
    }

    pub fn coalesce_spans(&self, mut resolved: Vec<ResolvedSpan>) -> Vec<CoalescedSpan> {
        resolved.sort_by_key(|item| {
            (
                item.span.start,
                std::cmp::Reverse(item.span.end),
                item.order,
            )
        });
        let mut clusters: Vec<(Range<usize>, Vec<ResolvedSpan>)> = Vec::new();
        for item in resolved {
            if let Some((cluster_span, members)) = clusters.last_mut()
                && (item.span.start < cluster_span.end || item.span == *cluster_span)
            {
                cluster_span.end = cluster_span.end.max(item.span.end);
                members.push(item);
            } else {
                clusters.push((item.span.clone(), vec![item]));
            }
        }
        clusters.sort_by_key(|(_, members)| {
            members.iter().map(|m| m.order).min().unwrap_or(usize::MAX)
        });
        clusters
            .into_iter()
            .map(|(span, mut members)| {
                members.sort_by_key(|m| m.order);
                let first = self.line(span.start);
                let last = self.line(span.end.saturating_sub(1).max(span.start));
                if members.len() == 1 {
                    let item = &members[0];
                    let label = match &item.id_label {
                        Some(id) => format!("{id} L{first}-{last}"),
                        None => format!("L{first}-{last}"),
                    };
                    return CoalescedSpan {
                        span,
                        first,
                        last,
                        anchor: item.anchor.clone(),
                        label,
                    };
                }
                if let Some(primary_idx) = members
                    .iter()
                    .position(|m| m.span == span && m.id_label.is_some())
                {
                    let primary = &members[primary_idx];
                    let primary_id = primary.id_label.as_deref().unwrap();
                    let mut included = Vec::new();
                    for (idx, other) in members.iter().enumerate() {
                        if idx == primary_idx {
                            continue;
                        }
                        let tag = other
                            .id_label
                            .clone()
                            .unwrap_or_else(|| format!("L{}-{}", other.first, other.last));
                        if tag != primary_id && !included.contains(&tag) {
                            included.push(tag);
                        }
                    }
                    let label = if included.is_empty() {
                        format!("{primary_id} L{first}-{last}")
                    } else {
                        format!(
                            "{primary_id} L{first}-{last} (includes {})",
                            included.join(", ")
                        )
                    };
                    CoalescedSpan {
                        span,
                        first,
                        last,
                        anchor: primary.anchor.clone(),
                        label,
                    }
                } else {
                    let mut ids = Vec::new();
                    for member in &members {
                        if let Some(id) = &member.id_label
                            && !ids.contains(id)
                        {
                            ids.push(id.clone());
                        }
                    }
                    let label = if ids.is_empty() {
                        format!("L{first}-{last}")
                    } else {
                        format!("L{first}-{last} (includes {})", ids.join(", "))
                    };
                    CoalescedSpan {
                        span,
                        first,
                        last,
                        anchor: format!("{}#L{first}-{last}", self.revision),
                        label,
                    }
                }
            })
            .collect()
    }

    /// Trims strictly redundant outline signatures while preserving all semantic
    /// details (visibility, modifiers, generics, parameters, extends/implements,
    /// return types, and receivers):
    /// - Imports strip a redundant leading `import ` / `use ` / `from ` keyword
    ///   (preserving modifiers such as `pub use` and distinct directives like
    ///   `alias`, `#import`, `#include`, or `using`).
    /// - Markdown blocks drop signatures already conveyed by their kind and name.
    /// - Plain Rust types drop `{kind} {name}` when no modifiers or generics follow.
    /// - Polyglot declarations strip only the redundant leading `{kw} {name}`
    ///   (preserving `export`, `export default`, `async`, and all other modifiers).
    fn slim_signature(&self, entry: &Entry, signature: String) -> String {
        if entry.kind == "import" {
            for kw in ["import ", "use ", "from "] {
                if let Some(rest) = signature.strip_prefix(kw) {
                    let trimmed = rest.trim_start();
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
            return signature;
        }
        if self.is_markdown
            && matches!(
                entry.kind.as_str(),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "frontmatter" | "code" | "table"
            )
        {
            return String::new();
        }
        let short = entry.name.rsplit("::").next().unwrap_or(&entry.name);
        if self.is_rust && matches!(entry.kind.as_str(), "struct" | "enum" | "trait" | "union") {
            if signature == format!("{} {short}", entry.kind) {
                return String::new();
            }
            return signature;
        }
        if let Some(grammar) = self.grammar
            && !short.is_empty()
        {
            return slim_polyglot_signature(grammar, &entry.kind, short, signature);
        }
        signature
    }

    fn fold_group(&self, entry: &Entry) -> Option<(&'static str, usize)> {
        if entry.kind == "import" {
            Some(("imports", 3))
        } else if entry.kind == "module" && self.text[entry.bytes.clone()].trim_end().ends_with(';')
        {
            Some(("modules", 3))
        } else if matches!(
            entry.kind.as_str(),
            "constant" | "const" | "static" | "variable"
        ) && self.line(entry.bytes.start)
            == self.line(entry.bytes.end.saturating_sub(1).max(entry.bytes.start))
        {
            Some(("constants", 5))
        } else {
            None
        }
    }

    fn row_for(&self, index: usize, entry: &Entry, raw_signature: String) -> Row {
        let signature = self.slim_signature(entry, raw_signature);
        let max_name = if self.is_notebook { 160 } else { 100 };
        let name = if entry.kind == "import" && entry.name == "import" {
            String::new()
        } else {
            clipped(&entry.name, max_name)
        };
        Row {
            id: index + 1,
            end_id: None,
            name,
            kind: entry.kind.clone(),
            first: self.line(entry.bytes.start),
            last: self.line(entry.bytes.end.saturating_sub(1)),
            signature: clipped(&signature, 160),
        }
    }

    pub fn page(
        &self,
        filter: &str,
        cursor: Option<&str>,
        limit: usize,
        budget: usize,
    ) -> Result<Page> {
        let start = match cursor {
            Some(cursor) => {
                let (rev, n) = cursor
                    .split_once('#')
                    .context("use the next cursor from the outline")?;
                ensure!(rev == self.revision, "stale page cursor");
                let index = n.parse::<usize>()?;
                ensure!(index > 0 && index <= self.entries.len(), "invalid cursor");
                index
            }
            None => 0,
        };
        let mut page = Page {
            revision: self.revision.clone(),
            lines: self.lines.len(),
            total_entries: self.entries.len(),
            parse_error: None,
            entries: Vec::new(),
            next: None,
            progress: None,
        };
        if let Some(error) = &self.parse_error {
            // Leave room for the cursor line and one short row.
            let room = budget.saturating_sub(page.display().len() + 42 + 32 + 1);
            page.parse_error = (room >= 32).then(|| clipped(error, room.min(240)));
        }
        let reserve = if budget >= 256 { 80 } else { 42 };
        let mut size = page.display().len() + reserve;
        let mut last = None;
        let filter = filter.to_lowercase();
        let terms = parse_match_terms(&filter);
        let words = |raw: &str| raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut index = start;
        while index < self.entries.len() {
            let e = &self.entries[index];
            // Fold runs of 3+ contiguous imports or external `mod name;` declarations,
            // or 5+ contiguous single-line constants/statics/variables, in unfiltered
            // outlines so large preamble blocks don't crowd real declarations off page 1.
            // Individual `#N` entry IDs stay unchanged for `expand` and `edit`, and
            // folded blocks expand directly with `#A..#B`.
            let (row, end_index) = if filter.is_empty() {
                self.folded_row(index, e, &words)
            } else {
                if !terms.is_empty() && !self.matches_terms(e, &terms, &words) {
                    index += 1;
                    continue;
                }
                let signature = words(&self.text[e.signature_start..e.header_end]);
                (self.row_for(index, e, signature), index)
            };
            let mut row = row;
            let row_size = row.display().len();
            if let Some(id) = last
                && (page.entries.len() == limit || size + row_size > budget)
            {
                page.next = Some(self.reference(id));
                break;
            }
            if size + row_size > budget {
                row.signature.clear();
                let remaining = budget.saturating_sub(size + row.display().len() - row.name.len());
                row.name = clipped(&row.name, remaining);
            }
            size += row.display().len();
            page.entries.push(row);
            last = Some(end_index);
            index = end_index + 1;
        }
        if let Some(shown) = page.next_index() {
            let remaining = self.entries.len().saturating_sub(shown);
            if remaining > 0 {
                let noun = if remaining == 1 { "entry" } else { "entries" };
                let line = format!(
                    "… {remaining} more {noun} ({shown} of {})\n",
                    self.entries.len()
                );
                if page.display().len() + line.len() <= budget {
                    page.progress = Some(line);
                }
            }
        }
        Ok(page)
    }

    /// Slimmed, folded outline rows for a directory skeleton.
    ///
    /// Preserves every `#N` / `#A..#B` ID and `L<first>-<last>` range for direct
    /// `justless expand FILE REV#N` follow-up, folds 3+ imports/modules and 5+
    /// single-line constants, and (when unfiltered) collapses inline Rust test
    /// modules into a single module row so production API signatures stay first.
    pub fn skeleton_rows(&self, filter: &str) -> Vec<Row> {
        let filter_lower = filter.to_lowercase();
        let terms = parse_match_terms(&filter_lower);
        let words = |raw: &str| raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut rows = Vec::new();
        let mut index = 0usize;
        while index < self.entries.len() {
            let e = &self.entries[index];
            let (row, end_index) = if terms.is_empty() {
                let mut run_end = index + 1;
                if self.is_rust && self.is_test_module(e) {
                    while run_end < self.entries.len()
                        && self.entries[run_end].bytes.start >= e.bytes.start
                        && self.entries[run_end].bytes.end <= e.bytes.end
                    {
                        run_end += 1;
                    }
                }
                let inner = run_end - (index + 1);
                if inner > 0 {
                    let row = Row {
                        id: index + 1,
                        end_id: None,
                        name: clipped(&e.name, 100),
                        kind: e.kind.clone(),
                        first: self.line(e.bytes.start),
                        last: self.line(e.bytes.end.saturating_sub(1)),
                        signature: format!("({inner} inner)"),
                    };
                    (row, run_end - 1)
                } else {
                    self.folded_row(index, e, &words)
                }
            } else {
                if !self.matches_terms(e, &terms, &words) {
                    index += 1;
                    continue;
                }
                let signature = words(&self.text[e.signature_start..e.header_end]);
                (self.row_for(index, e, signature), index)
            };
            rows.push(row);
            index = end_index + 1;
        }
        rows
    }

    fn is_test_module(&self, entry: &Entry) -> bool {
        entry.kind == "module"
            && (entry.name == "tests"
                || entry.name.ends_with("::tests")
                || self
                    .text
                    .get(entry.bytes.start..entry.signature_start)
                    .is_some_and(|prefix| prefix.contains("cfg(test)")))
    }

    /// The row for entry `index`, folded with the entries after it into one
    /// `#A..#B` row when it starts a long enough run of its fold group, and the
    /// index of the last entry the row covers.
    fn folded_row(&self, index: usize, e: &Entry, words: &impl Fn(&str) -> String) -> (Row, usize) {
        if let Some((group, min_run)) = self.fold_group(e) {
            let mut run_end = index + 1;
            while run_end < self.entries.len()
                && self.fold_group(&self.entries[run_end]) == Some((group, min_run))
                && (group != "constants"
                    || entry_scope_prefix(e) == entry_scope_prefix(&self.entries[run_end]))
            {
                run_end += 1;
            }
            let run_len = run_end - index;
            if run_len >= min_run {
                let row = Row {
                    id: index + 1,
                    end_id: Some(run_end),
                    name: format!("{run_len} items"),
                    kind: group.into(),
                    first: self.line(e.bytes.start),
                    last: self.line(self.entries[run_end - 1].bytes.end.saturating_sub(1)),
                    signature: String::new(),
                };
                return (row, run_end - 1);
            }
        }
        let row = self.row_for(index, e, words(&self.text[e.signature_start..e.header_end]));
        (row, index)
    }

    /// Whether a filter term is in the entry's name or anywhere in its header,
    /// the docs and attributes that its row leaves out included.
    fn matches_terms(&self, e: &Entry, terms: &[&str], words: &impl Fn(&str) -> String) -> bool {
        let name = e.name.to_lowercase();
        let header = words(&self.text[e.bytes.start..e.header_end]).to_lowercase();
        terms
            .iter()
            .any(|term| name.contains(term) || header.contains(term))
    }

    /// The outline rows that overlap source lines `first..=last`, such as the
    /// window of a ranged Read, with their usual IDs. `None` when rows would not
    /// show where to look in the window: the file has no parser rows (a syntax
    /// error, or 80-line pages), or one row is the narrowest around more than half
    /// of the window's lines, such as a long function that holds the window.
    pub fn window(&self, first: usize, last: usize) -> Option<Window> {
        if first == 0
            || first > last
            || self.parse_error.is_some()
            || self.entries.iter().any(|entry| entry.kind == "text")
        {
            return None;
        }
        let overlapping: Vec<(usize, usize, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let lines = (
                    self.line(entry.bytes.start),
                    self.line(entry.bytes.end.saturating_sub(1)),
                );
                (lines.0 <= last && lines.1 >= first).then_some((index, lines.0, lines.1))
            })
            .collect();
        if overlapping.is_empty() {
            return None;
        }
        // Judge whether one individual declaration holds more than half the
        // window BEFORE folding runs of imports/modules/constants so a large
        // import preamble folds cleanly instead of falling back to raw text.
        let mut held = vec![0; overlapping.len()];
        for line in first..=last {
            let narrowest = (0..overlapping.len())
                .filter(|&pos| overlapping[pos].1 <= line && line <= overlapping[pos].2)
                .min_by_key(|&pos| overlapping[pos].2 - overlapping[pos].1);
            if let Some(pos) = narrowest {
                held[pos] += 1;
            }
        }
        let span = last - first + 1;
        if !held.iter().all(|&count| count * 2 <= span) {
            return None;
        }
        let words = |raw: &str| raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut rows = Vec::with_capacity(overlapping.len());
        let mut pos = 0;
        while pos < overlapping.len() {
            let (entry_index, first_line, _) = overlapping[pos];
            let entry = &self.entries[entry_index];
            if let Some((group, min_run)) = self.fold_group(entry) {
                let mut run_end = pos + 1;
                while run_end < overlapping.len()
                    && overlapping[run_end].0 == overlapping[run_end - 1].0 + 1
                    && self.fold_group(&self.entries[overlapping[run_end].0])
                        == Some((group, min_run))
                    && (group != "constants"
                        || entry_scope_prefix(entry)
                            == entry_scope_prefix(&self.entries[overlapping[run_end].0]))
                {
                    run_end += 1;
                }
                let run_len = run_end - pos;
                if run_len >= min_run {
                    let (last_entry_index, _, last_line) = overlapping[run_end - 1];
                    rows.push(Row {
                        id: entry_index + 1,
                        end_id: Some(last_entry_index + 1),
                        name: format!("{run_len} items"),
                        kind: group.into(),
                        first: first_line,
                        last: last_line,
                        signature: String::new(),
                    });
                    pos = run_end;
                    continue;
                }
            }
            rows.push(self.row_for(
                entry_index,
                entry,
                words(&self.text[entry.signature_start..entry.header_end]),
            ));
            pos += 1;
        }
        Some(Window {
            revision: self.revision.clone(),
            lines: self.lines.len(),
            first,
            last,
            rows,
        })
    }
}

/// The outline rows around a window of a file, from `Snapshot::window`.
pub struct Window {
    revision: String,
    lines: usize,
    first: usize,
    last: usize,
    rows: Vec<Row>,
}

impl Window {
    /// The revision, the window and one line per row, with signatures unless
    /// `signatures` is false.
    pub fn display(&self, signatures: bool) -> String {
        let mut out = format!(
            "revision {} · {} lines · window L{}-{}\n",
            self.revision, self.lines, self.first, self.last
        );
        for row in &self.rows {
            out.push_str(&row.display_with_signatures(signatures));
        }
        out
    }
}

/// Zero-dependency structural outline entries for Jupyter notebooks (`.ipynb`).
/// Strips base64/HTML cell outputs from the outline while surfacing markdown headings,
/// code signatures, execution errors, and stripped media notes with exact cell byte spans.
fn notebook_entries(text: &str) -> Vec<Entry> {
    use serde_json::Value;
    let Ok(Value::Object(root)) =
        serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(text))
    else {
        return Vec::new();
    };
    let Some(cells) = root
        .get("cells")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty() && c.iter().all(Value::is_object))
    else {
        return Vec::new();
    };
    let Some(spans) = notebook_cell_spans(text).filter(|s| s.len() == cells.len()) else {
        return Vec::new();
    };
    cells
        .iter()
        .zip(spans)
        .map(|(cell, span)| {
            let (kind, name) = notebook_cell_summary(cell);
            Entry {
                name,
                kind: kind.into(),
                signature_start: span.start,
                header_end: span.start,
                bytes: span,
            }
        })
        .collect()
}

/// Exact `[start..end]` byte spans of each element in the top-level `"cells"` array.
fn notebook_cell_spans(text: &str) -> Option<Vec<Range<usize>>> {
    let b = text.as_bytes();
    let mut pos = if text.starts_with('\u{feff}') { 3 } else { 0 };
    let skip_ws = |p: &mut usize| {
        while b.get(*p).is_some_and(u8::is_ascii_whitespace) {
            *p += 1;
        }
    };
    let skip_str = |p: &mut usize| -> Option<Range<usize>> {
        (b.get(*p) == Some(&b'"')).then_some(())?;
        let start = *p;
        *p += 1;
        while *p < b.len() {
            match b[*p] {
                b'\\' => *p = (*p + 2 <= b.len()).then_some(*p + 2)?,
                b'"' => {
                    *p += 1;
                    return Some(start..*p);
                }
                _ => *p += 1,
            }
        }
        None
    };
    let skip_val = |p: &mut usize| -> Option<()> {
        skip_ws(p);
        match *b.get(*p)? {
            b'"' => skip_str(p).map(|_| ()),
            b'{' | b'[' => {
                let mut depth = 0usize;
                while *p < b.len() {
                    match b[*p] {
                        b'"' => {
                            skip_str(p)?;
                        }
                        b'{' | b'[' => {
                            depth += 1;
                            *p += 1;
                        }
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            *p += 1;
                            if depth == 0 {
                                return Some(());
                            }
                        }
                        _ => *p += 1,
                    }
                }
                None
            }
            _ => {
                let start = *p;
                while b
                    .get(*p)
                    .is_some_and(|c| !c.is_ascii_whitespace() && !matches!(c, b',' | b'}' | b']'))
                {
                    *p += 1;
                }
                (*p > start).then_some(())
            }
        }
    };

    skip_ws(&mut pos);
    (b.get(pos) == Some(&b'{')).then_some(())?;
    pos += 1;
    let mut found = None;
    loop {
        skip_ws(&mut pos);
        if b.get(pos) == Some(&b'}') {
            return found;
        }
        let key: String = serde_json::from_str(&text[skip_str(&mut pos)?]).ok()?;
        skip_ws(&mut pos);
        (b.get(pos) == Some(&b':')).then_some(())?;
        pos += 1;
        skip_ws(&mut pos);
        if key == "cells" {
            (b.get(pos) == Some(&b'[')).then_some(())?;
            pos += 1;
            let mut spans = Vec::new();
            loop {
                skip_ws(&mut pos);
                if b.get(pos) == Some(&b']') {
                    pos += 1;
                    break;
                }
                let start = pos;
                skip_val(&mut pos)?;
                spans.push(start..pos);
                skip_ws(&mut pos);
                match b.get(pos) {
                    Some(b',') => pos += 1,
                    Some(b']') => {
                        pos += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            found = Some(spans);
        } else {
            skip_val(&mut pos)?;
        }
        skip_ws(&mut pos);
        match b.get(pos) {
            Some(b',') => pos += 1,
            Some(b'}') => return found,
            _ => return None,
        }
    }
}

fn notebook_cell_summary(cell: &serde_json::Value) -> (&'static str, String) {
    use serde_json::Value;
    let source = match cell.get("source") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    };
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    match cell.get("cell_type").and_then(Value::as_str) {
        Some("markdown") => {
            let (mut in_fence, mut first) = (false, None);
            for line in source.lines().map(str::trim).filter(|l| !l.is_empty()) {
                first.get_or_insert_with(|| words(line));
                if line.starts_with("```") || line.starts_with("~~~") {
                    in_fence = !in_fence;
                } else if !in_fence {
                    let h = line.bytes().take_while(|&b| b == b'#').count();
                    if (1..=6).contains(&h)
                        && line[h..].starts_with([' ', '\t'])
                        && !line[h..].trim().is_empty()
                    {
                        return ("md", clipped(&words(line), 80));
                    }
                }
            }
            (
                "md",
                clipped(&first.unwrap_or_else(|| "(empty)".into()), 80),
            )
        }
        Some("code") => {
            let exec = cell
                .get("execution_count")
                .and_then(Value::as_i64)
                .map_or_else(|| "[ ]".into(), |n| format!("[{n}]"));
            let (mut sig, mut first_code, mut first_any) = (None, None, None);
            for line in source.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let c = words(line);
                first_any.get_or_insert_with(|| c.clone());
                if !line.starts_with('#') {
                    if ["def ", "async def ", "class "]
                        .iter()
                        .any(|p| line.starts_with(p))
                    {
                        sig = Some(c);
                        break;
                    }
                    first_code.get_or_insert(c);
                }
            }
            let base = format!(
                "{exec} {}",
                sig.or(first_code)
                    .or(first_any)
                    .unwrap_or_else(|| "(empty)".into())
            );
            let suffix = notebook_outputs_suffix(cell.get("outputs"));
            let cap = 160usize.saturating_sub(suffix.len()).min(80);
            ("cell", format!("{}{suffix}", clipped(&base, cap)))
        }
        _ => {
            let first = source
                .lines()
                .map(words)
                .find(|l| !l.is_empty())
                .unwrap_or_else(|| "(empty)".into());
            ("raw", clipped(&first, 80))
        }
    }
}

fn notebook_outputs_suffix(outputs: Option<&serde_json::Value>) -> String {
    use serde_json::Value;
    let Some(items) = outputs.and_then(Value::as_array) else {
        return String::new();
    };
    let (mut err_msg, mut media_bytes, mut text_bytes) = (None::<String>, 0usize, 0usize);
    let (mut best_media, mut best_text) = (None::<(u8, usize, &str)>, None::<(usize, &str)>);

    for out in items {
        match out.get("output_type").and_then(Value::as_str).unwrap_or("") {
            "error" if err_msg.is_none() => {
                let field = |k| {
                    out.get(k)
                        .and_then(Value::as_str)
                        .map(strip_ansi_ws)
                        .unwrap_or_default()
                };
                let (en, ev) = (field("ename"), field("evalue"));
                err_msg = Some(match (en.is_empty(), ev.is_empty()) {
                    (false, false) => format!("{en}: {ev}"),
                    (false, true) => en,
                    (true, false) => ev,
                    (true, true) => "error".into(),
                });
            }
            "display_data" | "execute_result" => {
                let Some(data) = out.get("data").and_then(Value::as_object) else {
                    continue;
                };
                let (mut best, mut rich_sum, mut plain_sum) = (None, 0usize, 0usize);
                for (mime, val) in data {
                    let size = json_payload_bytes(val);
                    if size == 0 {
                        continue;
                    }
                    let prio = if mime.starts_with("image/") {
                        3
                    } else if mime == "text/html"
                        || ["application/", "audio/", "video/"]
                            .iter()
                            .any(|p| mime.starts_with(p))
                    {
                        2
                    } else {
                        0
                    };
                    if prio > 0 {
                        rich_sum += size;
                        if best.is_none_or(|(p, s, _)| (prio, size) > (p, s)) {
                            best = Some((prio, size, mime.as_str()));
                        }
                    } else {
                        plain_sum += size;
                    }
                }
                if let Some((p, s, m)) = best {
                    media_bytes += rich_sum;
                    if best_media.is_none_or(|(bp, bs, _)| (p, s) > (bp, bs)) {
                        best_media = Some((p, s, m));
                    }
                } else if plain_sum > 0 {
                    text_bytes += plain_sum;
                    if best_text.is_none_or(|(bs, _)| plain_sum > bs) {
                        best_text = Some((plain_sum, "text/plain"));
                    }
                }
            }
            "stream" => {
                let size = out.get("text").map_or(0, json_payload_bytes);
                if size > 0 {
                    text_bytes += size;
                    let name = out.get("name").and_then(Value::as_str).unwrap_or("stdout");
                    if best_text.is_none_or(|(bs, _)| size > bs) {
                        best_text = Some((size, name));
                    }
                }
            }
            _ => {}
        }
    }

    let mut suffix = String::new();
    if let Some(err) = err_msg {
        suffix.push_str(&format!(" [error: {}]", clipped(&err, 56)));
    }
    if let Some((_, _, mime)) = best_media {
        let total = justless_core::text::human_bytes((media_bytes + text_bytes) as u64);
        suffix.push_str(&format!(" (+output: {total} {})", clipped(mime, 24)));
    } else if text_bytes >= 512
        && let Some((_, label)) = best_text
    {
        let total = justless_core::text::human_bytes(text_bytes as u64);
        suffix.push_str(&format!(" (+output: {total} {})", clipped(label, 24)));
    }
    suffix
}

fn json_payload_bytes(val: &serde_json::Value) -> usize {
    match val {
        serde_json::Value::String(s) => s.len(),
        serde_json::Value::Array(arr) => arr.iter().map(json_payload_bytes).sum(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| k.len() + json_payload_bytes(v))
            .sum(),
        _ => 0,
    }
}

fn strip_ansi_ws(s: &str) -> String {
    let (mut out, b, mut i) = (String::with_capacity(s.len()), s.as_bytes(), 0);
    while i < b.len() {
        if b[i] == 0x1b && b.get(i + 1) == Some(&b'[') {
            i += 2;
            while b.get(i).is_some_and(|c| (0x20..=0x3f).contains(c)) {
                i += 1;
            }
            if b.get(i).is_some_and(|c| (0x40..=0x7e).contains(c)) {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_match_terms(filter_lower: &str) -> Vec<&str> {
    if !filter_lower.is_empty() && !filter_lower.contains(' ') && filter_lower.contains('|') {
        let parts: Vec<&str> = filter_lower.split('|').collect();
        if parts.iter().all(|part| !part.is_empty()) {
            parts
        } else {
            vec![filter_lower]
        }
    } else if filter_lower.is_empty() {
        Vec::new()
    } else {
        vec![filter_lower]
    }
}

fn entry_scope_prefix(entry: &Entry) -> Option<&str> {
    entry.name.rsplit_once("::").map(|(prefix, _)| prefix)
}

fn is_signature_ident_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '?' | '!')
}

fn polyglot_keywords(kind: &str) -> &'static [&'static str] {
    match kind {
        "class" => &["class"],
        "interface" => &["interface"],
        "struct" => &["struct"],
        "enum" => &["enum"],
        "trait" => &["trait"],
        "protocol" => &["protocol", "defprotocol"],
        "module" => &["module", "defmodule"],
        "object" => &["object"],
        "mixin" => &["mixin"],
        "extension" => &["extension"],
        "actor" => &["actor"],
        "function" | "method" => &["function", "def", "func", "fun", "fn"],
        "macro" => &["macro", "defmacro"],
        "type" => &["type", "typealias"],
        _ => &[],
    }
}

/// Strips strictly redundant leading `{kw} {short}` from Tree-sitter outline
/// signatures while keeping visibility/modifiers (`export`, `export default`,
/// `async`, `pub`, `final`, `abstract`, `case`, `defp`, `local`, `static`, …),
/// generics, parameters, extends/implements, receivers, and return types intact.
fn slim_polyglot_signature(grammar: Grammar, kind: &str, short: &str, signature: String) -> String {
    // Go `type_spec` headers start with the type name (`Server struct`, `Handler interface`,
    // `Cache[K comparable, V any] struct`, `UserID string`). Strip only the repeated name,
    // preserving `struct`/`interface`/generics/underlying type.
    if grammar == Grammar::Go
        && kind == "type"
        && let Some(rest) = signature.strip_prefix(short)
        && rest
            .chars()
            .next()
            .is_none_or(|c| !is_signature_ident_char(c))
    {
        return rest.trim_start().to_owned();
    }
    if matches!(kind, "struct" | "interface") && signature == format!("type {short} {kind}") {
        return String::new();
    }
    if kind == "test" && signature == format!("test {short}") {
        return String::new();
    }
    let keywords = polyglot_keywords(kind);
    if keywords.is_empty() {
        return signature;
    }
    const PRESERVED_PREFIXES: &[&str] = &[
        "export default async ",
        "export default ",
        "export async ",
        "export ",
        "async ",
        "",
    ];
    for &prefix in PRESERVED_PREFIXES {
        let Some(after_prefix) = signature.strip_prefix(prefix) else {
            continue;
        };
        for &kw in keywords {
            let Some(after_kw) = after_prefix
                .strip_prefix(kw)
                .and_then(|s| s.strip_prefix(' '))
            else {
                continue;
            };
            let Some(after_name) = after_kw.strip_prefix(short) else {
                continue;
            };
            if after_name
                .chars()
                .next()
                .is_some_and(is_signature_ident_char)
            {
                continue;
            }
            let tail = after_name.trim_start();
            // A bare Python block colon (`class Foo:`) adds no info once `class Foo` is shown.
            let tail = if tail == ":" { "" } else { tail };
            if prefix.is_empty() {
                return tail.to_owned();
            }
            // Never turn `export type X = Y` into `export = Y` (distinct CommonJS syntax).
            if tail.starts_with('=') {
                return signature;
            }
            let kept = prefix.trim_end();
            return if tail.is_empty() {
                kept.to_owned()
            } else {
                format!("{kept} {tail}")
            };
        }
    }
    signature
}

/// Offsets within a Rust declaration where its signature starts, after outer
/// attributes and doc comments, and where its body begins. Token groups
/// distinguish a declaration's body from braces inside attributes, types,
/// patterns, strings and comments.
fn rust_header(fragment: &str) -> (usize, usize) {
    use proc_macro2::{Delimiter, TokenTree};
    let Ok(tokens) = fragment.parse::<proc_macro2::TokenStream>() else {
        return (0, fragment.len());
    };
    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut first = 0;
    // `#[…]`, and `///` comments, which lex as `#[doc = "…"]`.
    while let Some(TokenTree::Punct(hash)) = tokens.get(first)
        && hash.as_char() == '#'
        && let Some(TokenTree::Group(group)) = tokens.get(first + 1)
        && group.delimiter() == Delimiter::Bracket
    {
        first += 2;
    }
    let start = tokens
        .get(first)
        .map_or(0, |token| token.span().byte_range().start);
    let body = &fragment[start..];
    // For multi-line or long `const`/`static` items, stop before the top-level `=`
    // so outlines keep the name and type without dumping 160 bytes of regex/array/
    // query initializer noise. Short single-line scalars keep their `= value`.
    let trim_initializer =
        is_const_or_static(&tokens[first..]) && (body.contains('\n') || body.len() > 80);
    let end = tokens[first..]
        .iter()
        .find_map(|token| match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                Some(group.span_open().byte_range().start)
            }
            TokenTree::Punct(punct) if trim_initializer && punct.as_char() == '=' => {
                Some(punct.span().byte_range().start)
            }
            _ => None,
        })
        .unwrap_or(fragment.len());
    (start, end.max(start))
}

/// Whether `tokens` (after outer attributes) begin a `const` or `static` value
/// declaration rather than a `const fn` / `const unsafe fn` / `const extern fn`.
fn is_const_or_static(tokens: &[proc_macro2::TokenTree]) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    let mut i = 0;
    if matches!(tokens.get(i), Some(TokenTree::Ident(id)) if id == "pub") {
        i += 1;
        if matches!(tokens.get(i), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
        {
            i += 1;
        }
    }
    if matches!(tokens.get(i), Some(TokenTree::Ident(id)) if id == "unsafe") {
        i += 1;
    }
    match tokens.get(i) {
        Some(TokenTree::Ident(id)) if id == "static" => true,
        Some(TokenTree::Ident(id)) if id == "const" => !matches!(
            tokens.get(i + 1),
            Some(TokenTree::Ident(next)) if next == "fn" || next == "unsafe" || next == "extern"
        ),
        _ => false,
    }
}

pub struct ResolvedSpan {
    pub order: usize,
    pub span: Range<usize>,
    pub first: usize,
    pub last: usize,
    pub id_label: Option<String>,
    pub anchor: String,
}

pub struct CoalescedSpan {
    pub span: Range<usize>,
    pub first: usize,
    pub last: usize,
    pub anchor: String,
    pub label: String,
}

/// The inclusive 1-based `(first, last)` outline-entry IDs of an `A..#B` or
/// `A..B` target (after the leading `#` has been stripped by `split_selector`).
pub fn entry_range(target: &str) -> Option<(usize, usize)> {
    let (start, end) = target.split_once("..")?;
    let end = end.strip_prefix('#').unwrap_or(end);
    let first = start.parse::<usize>().ok()?;
    let last = end.parse::<usize>().ok()?;
    Some((first, last))
}

/// A selector's embedded revision, if any, and its target.
pub fn split_selector(selector: &str) -> (Option<&str>, &str) {
    selector
        .split_once('#')
        .filter(|(r, t)| {
            (r.is_empty() && (t.parse::<usize>().is_ok() || entry_range(t).is_some()))
                || (r.len() == 24 && r.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .map_or((None, selector), |(r, t)| ((!r.is_empty()).then_some(r), t))
}

pub fn has_windows_drive_prefix(spec: &str) -> bool {
    let bytes = spec.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// The `A-B` of an `LA-B` or `LA-LB` target.
pub fn line_range(target: &str) -> Option<&str> {
    target.strip_prefix('L').filter(|range| {
        range.starts_with(|c: char| c.is_ascii_digit())
            && range
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'L'))
    })
}

/// Split a comma-separated list of selectors (`REV#10,#11,#20`, `L1-5,L20-25`,
/// `foo,bar`) while leaving prose selectors such as Markdown headings containing
/// commas (`"Setup, usage, and tips"`) intact.
pub fn split_expand_selectors<'a>(source: &Snapshot, selector: &'a str) -> Vec<&'a str> {
    if !selector.contains(',') {
        return vec![selector];
    }
    let parts: Vec<&str> = selector.split(',').map(str::trim).collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|part| part.is_empty() || part.contains(char::is_whitespace))
    {
        return vec![selector];
    }
    let has_ref_syntax = parts
        .iter()
        .any(|part| part.contains('#') || line_range(split_selector(part).1).is_some());
    if !has_ref_syntax && source.entries.iter().any(|entry| entry.name == selector) {
        return vec![selector];
    }
    parts
}

/// Line ranges resolve without the outline, so they skip the parser.
pub fn needs_outline(selector: &str) -> bool {
    if selector.contains(',') {
        let parts: Vec<&str> = selector.split(',').map(str::trim).collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|part| !part.is_empty() && !part.contains(char::is_whitespace))
        {
            return parts
                .iter()
                .any(|part| line_range(split_selector(part).1).is_none());
        }
    }
    line_range(split_selector(selector).1).is_none()
}

pub fn clipped(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    if max < 3 {
        return String::new();
    }
    let mut end = max - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[derive(Serialize)]
pub struct Page {
    pub revision: String,
    pub lines: usize,
    pub total_entries: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    pub entries: Vec<Row>,
    pub next: Option<String>,
    #[serde(skip)]
    pub progress: Option<String>,
}
#[derive(Clone, Serialize)]
pub struct Row {
    pub id: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_id: Option<usize>,
    pub kind: String,
    pub name: String,
    pub first: usize,
    pub last: usize,
    pub signature: String,
}
impl Row {
    pub fn display(&self) -> String {
        self.display_with_signatures(true)
    }

    pub fn display_with_signatures(&self, signatures: bool) -> String {
        if let Some(end_id) = self.end_id {
            format!(
                "#{}..#{} L{}-{} {} ({})\n",
                self.id, end_id, self.first, self.last, self.kind, self.name
            )
        } else if self.name.is_empty() {
            if !signatures || self.signature.is_empty() {
                format!("#{} L{}-{} {}\n", self.id, self.first, self.last, self.kind)
            } else {
                format!(
                    "#{} L{}-{} {} {}\n",
                    self.id, self.first, self.last, self.kind, self.signature
                )
            }
        } else if !signatures || self.signature.is_empty() {
            format!(
                "#{} L{}-{} {} {}\n",
                self.id, self.first, self.last, self.kind, self.name
            )
        } else {
            format!(
                "#{} L{}-{} {} {}  {}\n",
                self.id, self.first, self.last, self.kind, self.name, self.signature
            )
        }
    }
}
impl Page {
    pub fn next_index(&self) -> Option<usize> {
        self.next
            .as_deref()?
            .split_once('#')?
            .1
            .parse::<usize>()
            .ok()
    }

    pub fn display(&self) -> String {
        let mut out = format!("revision {} · {} lines\n", self.revision, self.lines);
        if let Some(error) = &self.parse_error {
            out.push_str(error);
            out.push('\n');
        }
        for row in &self.entries {
            out.push_str(&row.display());
        }
        if let Some(next) = &self.next {
            if let Some(progress) = &self.progress {
                out.push_str(progress);
            }
            out.push_str(&format!("next --after {next}\n"));
        }
        out
    }
}

pub fn prefers_hcl_config_outline(file: &str) -> bool {
    Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "terragrunt.hcl" | ".terraform.lock.hcl" | "terraform.lock.hcl"
            )
        })
}
