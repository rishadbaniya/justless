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
    file: String,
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
    /// Whether this file is a structured JSON/JSONC/YAML/TOML/HCL config file.
    is_structured_config: bool,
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
            file: file.to_owned(),
            text,
            revision,
            lines,
            entries: Vec::new(),
            parse_error: None,
            is_rust: false,
            is_markdown: false,
            is_notebook: false,
            grammar: None,
            is_structured_config: false,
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
        self.is_structured_config = is_structured_config_file(file);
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
            if grammar == Grammar::Sql {
                self.enhance_sql_entries();
            }
            if grammar == Grammar::Hcl {
                self.sanitize_hcl_entries();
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
                let header_end = if in_key
                    || crate::config_outline::is_env_file(file)
                    || crate::config_outline::is_tfvars_file(file)
                    || crate::config_outline::line_may_show_credential(label)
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
            let blocks = if ext.as_deref() == Some("mdx") {
                let masked = mask_mdx_lines(&lines);
                justless_core::markdown::outline_blocks(&masked)
            } else {
                justless_core::markdown::outline_blocks(&lines)
            };
            let entries: Vec<Entry> = blocks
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
                "stale revision {supplied} for {} (current is {}); run `justless read {} --outline` for a fresh revision",
                self.file,
                self.revision,
                self.file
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
    /// - Structured JSON/JSONC/YAML/TOML/HCL entries drop bare opening delimiters
    ///   (`{`, `[`) on multi-line blocks while keeping scalars, empty `{}`/`[]`,
    ///   and inline objects/arrays intact.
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
        if self.is_structured_config
            && entry.kind != "text"
            && matches!(signature.as_str(), "{" | "[")
            && self.line(entry.bytes.start)
                < self.line(entry.bytes.end.saturating_sub(1).max(entry.bytes.start))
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

    fn signature_text(&self, entry: &Entry) -> String {
        collapse_signature(
            &self.text[entry.signature_start..entry.header_end],
            self.is_rust,
        )
    }

    fn row_for(&self, index: usize, entry: &Entry, raw_signature: String) -> Row {
        let mut signature = self.slim_signature(entry, raw_signature);
        if self.is_rust
            && entry.kind != "import"
            && entry.signature_start > entry.bytes.start
            && let Some(prefix) = self.text.get(entry.bytes.start..entry.signature_start)
            && let Some(cfg) = rust_cfg_prefix(prefix)
        {
            signature = if signature.is_empty() {
                cfg
            } else {
                format!("{cfg} {signature}")
            };
        }
        let max_name = if self.is_notebook {
            160
        } else if self.is_structured_config {
            128
        } else {
            100
        };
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
            last: self.line(entry.bytes.end.saturating_sub(1).max(entry.bytes.start)),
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
        self.page_filtered(filter, "", cursor, limit, budget)
    }

    pub fn page_filtered(
        &self,
        filter: &str,
        kind: &str,
        cursor: Option<&str>,
        limit: usize,
        budget: usize,
    ) -> Result<Page> {
        let start = match cursor {
            Some(cursor) => {
                let (rev, n) = cursor.split_once('#').with_context(|| {
                    format!(
                        "invalid page cursor `{cursor}`; use the `next --after REV#N` cursor from `justless read {} --outline`",
                        self.file
                    )
                })?;
                ensure!(
                    rev == self.revision,
                    "stale page cursor for {} (got {rev}, current is {}); run `justless read {} --outline` to restart pagination",
                    self.file,
                    self.revision,
                    self.file
                );
                if let Some((first, last)) = entry_range(n) {
                    ensure!(
                        first >= 1 && first <= last && last <= self.entries.len(),
                        "invalid page cursor `{cursor}`: entry range #{first}..#{last} is outside 1..={}",
                        self.entries.len()
                    );
                    last
                } else {
                    let index = n.parse::<usize>().with_context(|| {
                        format!(
                            "invalid page cursor `{cursor}`; expected REV#N from `next --after`"
                        )
                    })?;
                    ensure!(
                        index > 0 && index <= self.entries.len(),
                        "invalid page cursor `{cursor}`: entry #{index} is outside 1..={}",
                        self.entries.len()
                    );
                    index
                }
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
        let next_line_max = "next --after \n".len()
            + self.revision.len()
            + 1
            + self.entries.len().max(1).to_string().len();
        let reserve = if budget >= 256 {
            80.max(next_line_max)
        } else {
            42.max(next_line_max)
        };
        if let Some(error) = &self.parse_error {
            // Leave room for the cursor line and one short row.
            let room = budget.saturating_sub(page.display().len() + reserve + 32 + 1);
            page.parse_error = (room >= 32).then(|| clipped(error, room.min(240)));
        }
        let mut size = page.display().len() + reserve;
        let mut last = None;
        let filter = filter.to_lowercase();
        let terms = parse_match_terms(&filter);
        let kind_lower = kind.to_lowercase();
        let kinds = parse_kind_terms(&kind_lower);
        let filtered = !terms.is_empty() || !kinds.is_empty();
        let mut index = start;
        while index < self.entries.len() {
            let e = &self.entries[index];
            // Fold runs of 3+ contiguous imports or external `mod name;` declarations,
            // or 5+ contiguous single-line constants/statics/variables, in unfiltered
            // outlines so large preamble blocks don't crowd real declarations off page 1.
            // Individual `#N` entry IDs stay unchanged for `expand` and `edit`, and
            // folded blocks expand directly with `#A..#B`.
            let (row, end_index) = if !filtered {
                self.folded_row(index, e)
            } else {
                if !matches_kind(e, &kinds) || (!terms.is_empty() && !self.matches_terms(e, &terms))
                {
                    index += 1;
                    continue;
                }
                let signature = self.signature_text(e);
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
            let line = if filtered {
                let remaining = self.entries[shown..]
                    .iter()
                    .filter(|e| {
                        matches_kind(e, &kinds)
                            && (terms.is_empty() || self.matches_terms(e, &terms))
                    })
                    .count();
                if remaining > 0 {
                    let noun = if remaining == 1 {
                        "matching entry"
                    } else {
                        "matching entries"
                    };
                    Some(format!("… {remaining} more {noun}\n"))
                } else {
                    None
                }
            } else {
                let remaining = self.entries.len().saturating_sub(shown);
                if remaining > 0 {
                    let noun = if remaining == 1 { "entry" } else { "entries" };
                    Some(format!(
                        "… {remaining} more {noun} ({shown} of {})\n",
                        self.entries.len()
                    ))
                } else {
                    None
                }
            };
            if let Some(line) = line
                && page.display().len() + line.len() <= budget
            {
                page.progress = Some(line);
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
        self.skeleton_rows_filtered(filter, "")
    }

    pub fn skeleton_rows_filtered(&self, filter: &str, kind: &str) -> Vec<Row> {
        let filter_lower = filter.to_lowercase();
        let terms = parse_match_terms(&filter_lower);
        let kind_lower = kind.to_lowercase();
        let kinds = parse_kind_terms(&kind_lower);
        let filtered = !terms.is_empty() || !kinds.is_empty();
        let mut rows = Vec::new();
        let mut index = 0usize;
        while index < self.entries.len() {
            let e = &self.entries[index];
            let (row, end_index) = if !filtered {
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
                    self.folded_row(index, e)
                }
            } else {
                if !matches_kind(e, &kinds) || (!terms.is_empty() && !self.matches_terms(e, &terms))
                {
                    index += 1;
                    continue;
                }
                let signature = self.signature_text(e);
                (self.row_for(index, e, signature), index)
            };
            rows.push(row);
            index = end_index + 1;
        }
        rows
    }

    /// Trims verbose SQL DDL headers from tree-sitter definitions and adds
    /// exact-span outline entries for DDL statements tree-sitter omits
    /// (`CREATE [UNIQUE] INDEX`, `ALTER TABLE`, and any unparsed `CREATE` DDL).
    fn enhance_sql_entries(&mut self) {
        let ddl_entries = scan_sql_ddl_entries(&self.text);
        if ddl_entries.is_empty() {
            return;
        }
        let mut additions = Vec::new();
        for ddl in ddl_entries {
            if let Some(existing) = self.entries.iter_mut().find(|entry| {
                (entry.bytes.start <= ddl.bytes.start && ddl.bytes.start < entry.bytes.end)
                    || (ddl.bytes.start <= entry.bytes.start && entry.bytes.start < ddl.bytes.end)
            }) {
                // Repair compound SQL statements (e.g. SQLite/MySQL `BEGIN ... END;`
                // triggers/procedures) that tree-sitter truncated at an inner `;`,
                // while leaving normal statements that merely stop before trailing `;` intact.
                let only_trailing_semi = existing.bytes.end < ddl.bytes.end
                    && self
                        .text
                        .get(existing.bytes.end..ddl.bytes.end)
                        .is_some_and(|tail| tail.trim() == ";");
                if existing.bytes.start == ddl.bytes.start
                    && ddl.bytes.end > existing.bytes.end
                    && !only_trailing_semi
                {
                    existing.bytes.end = ddl.bytes.end;
                }
                let new_end = ddl
                    .header_end
                    .clamp(existing.signature_start, existing.bytes.end);
                existing.header_end = new_end;
                if existing.kind == "type" && ddl.kind == "enum" {
                    existing.kind = "enum".into();
                }
                if self
                    .text
                    .get(existing.bytes.start..existing.header_end)
                    .is_some_and(crate::config_outline::line_may_show_credential)
                {
                    existing.header_end = existing.signature_start;
                }
            } else {
                let header_end = if self
                    .text
                    .get(ddl.bytes.start..ddl.header_end)
                    .is_some_and(crate::config_outline::line_may_show_credential)
                {
                    ddl.signature_start
                } else {
                    ddl.header_end
                };
                additions.push(Entry {
                    name: ddl.name,
                    kind: ddl.kind.into(),
                    bytes: ddl.bytes,
                    signature_start: ddl.signature_start,
                    header_end,
                });
            }
        }
        self.entries.extend(additions);
    }

    /// Defense-in-depth secret guard for Tree-sitter HCL entries: ensures block
    /// headers stop before `{` even on syntax-error recovery and never carry
    /// redactable credentials or sensitive assignments in `bytes.start..header_end`.
    fn sanitize_hcl_entries(&mut self) {
        for entry in &mut self.entries {
            if entry.kind != "local"
                && let Some(sig) = self.text.get(entry.signature_start..entry.header_end)
                && let Some(brace) = sig.find('{')
            {
                entry.header_end = entry.signature_start + brace;
            }
            if let Some(span) = self.text.get(entry.bytes.start..entry.header_end)
                && (justless_core::redact::finds_secret(span)
                    || crate::config_outline::line_may_show_credential(span))
            {
                let safe = entry.bytes.start.min(entry.signature_start);
                entry.signature_start = safe;
                entry.header_end = safe;
            }
        }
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
    fn folded_row(&self, index: usize, e: &Entry) -> (Row, usize) {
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
        let row = self.row_for(index, e, self.signature_text(e));
        (row, index)
    }

    /// Whether a filter term is in the entry's name or anywhere in its header,
    /// the docs and attributes that its row leaves out included.
    fn matches_terms(&self, e: &Entry, terms: &[&str]) -> bool {
        let name = e.name.to_lowercase();
        let header = collapse_signature(&self.text[e.bytes.start..e.header_end], self.is_rust)
            .to_lowercase();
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
            rows.push(self.row_for(entry_index, entry, self.signature_text(entry)));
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

fn parse_kind_terms(kind_lower: &str) -> Vec<&str> {
    kind_lower
        .split(['|', ','])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

fn matches_kind(entry: &Entry, kinds: &[&str]) -> bool {
    if kinds.is_empty() {
        return true;
    }
    kinds.iter().any(|&kind| {
        if entry.kind.eq_ignore_ascii_case(kind) {
            return true;
        }
        let canonical = match kind {
            "horizontalpodautoscaler" => Some("hpa"),
            "persistentvolumeclaim" => Some("pvc"),
            "persistentvolume" => Some("pv"),
            "poddisruptionbudget" => Some("pdb"),
            "customresourcedefinition" => Some("crd"),
            "dependencies" => Some("deps"),
            _ => None,
        };
        if canonical.is_some_and(|alias| entry.kind.eq_ignore_ascii_case(alias)) {
            return true;
        }
        // Match Kubernetes CRD / multi-doc resource kind prefixes (`Certificate/prod/tls`,
        // `Deployment/web`) without colliding with Terraform `resource aws_s3_bucket.logs`.
        matches!(entry.kind.as_str(), "resource" | "document")
            && entry
                .name
                .split_once('/')
                .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(kind))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlTokKind {
    Word,
    QuotedIdent,
    StringLit,
    LParen,
    RParen,
    Dot,
    Semi,
    Comma,
    Other,
}

#[derive(Clone, Copy)]
struct SqlTok {
    kind: SqlTokKind,
    start: usize,
    end: usize,
}

struct SqlDdlEntry {
    name: String,
    kind: &'static str,
    bytes: Range<usize>,
    signature_start: usize,
    header_end: usize,
}

fn sql_dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut i = start + 1;
    if bytes.get(i) == Some(&b'$') {
        return Some(i + 1);
    }
    if bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        i += 1;
        while bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            i += 1;
        }
        if bytes.get(i) == Some(&b'$') {
            return Some(i + 1);
        }
    }
    None
}

fn tokenize_sql(src: &str) -> Vec<SqlTok> {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = if src.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if (b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') {
            let start = i;
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            toks.push(SqlTok {
                kind: SqlTokKind::StringLit,
                start,
                end: i,
            });
            continue;
        }
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            toks.push(SqlTok {
                kind: SqlTokKind::StringLit,
                start,
                end: i,
            });
            continue;
        }
        if b == b'$'
            && let Some(tag_end) = sql_dollar_tag_end(bytes, i)
        {
            let start = i;
            let tag = &bytes[start..tag_end];
            i = tag_end;
            let mut closed = false;
            while i + tag.len() <= bytes.len() {
                if &bytes[i..i + tag.len()] == tag {
                    i += tag.len();
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
            toks.push(SqlTok {
                kind: SqlTokKind::StringLit,
                start,
                end: i,
            });
            continue;
        }
        if b == b'"' || b == b'`' {
            let start = i;
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            toks.push(SqlTok {
                kind: SqlTokKind::QuotedIdent,
                start,
                end: i,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$'))
            {
                i += 1;
            }
            toks.push(SqlTok {
                kind: SqlTokKind::Word,
                start,
                end: i,
            });
            continue;
        }
        let kind = match b {
            b'(' => SqlTokKind::LParen,
            b')' => SqlTokKind::RParen,
            b'.' => SqlTokKind::Dot,
            b';' => SqlTokKind::Semi,
            b',' => SqlTokKind::Comma,
            _ => SqlTokKind::Other,
        };
        let step = src[i..].chars().next().map_or(1, char::len_utf8);
        toks.push(SqlTok {
            kind,
            start: i,
            end: i + step,
        });
        i += step;
    }
    toks
}

fn sql_is_kw(src: &str, tok: Option<&SqlTok>, kw: &str) -> bool {
    tok.is_some_and(|t| t.kind == SqlTokKind::Word && src[t.start..t.end].eq_ignore_ascii_case(kw))
}

fn split_sql_ddl_statements<'a>(src: &str, toks: &'a [SqlTok]) -> Vec<&'a [SqlTok]> {
    let mut stmts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut compound = 0usize;
    for idx in 0..toks.len() {
        let tok = toks[idx];
        match tok.kind {
            SqlTokKind::LParen => paren += 1,
            SqlTokKind::RParen => paren = paren.saturating_sub(1),
            SqlTokKind::Word
                if paren == 0 && idx > start && sql_is_kw(src, toks.get(start), "CREATE") =>
            {
                let word = &src[tok.start..tok.end];
                if word.eq_ignore_ascii_case("BEGIN")
                    || (word.eq_ignore_ascii_case("CASE") && compound > 0)
                {
                    compound += 1;
                } else if word.eq_ignore_ascii_case("END") && compound > 0 {
                    let next_is_control = toks.get(idx + 1).is_some_and(|next| {
                        next.kind == SqlTokKind::Word
                            && ["IF", "LOOP", "WHILE", "REPEAT", "FOR"]
                                .iter()
                                .any(|kw| src[next.start..next.end].eq_ignore_ascii_case(kw))
                    });
                    if !next_is_control {
                        compound -= 1;
                    }
                }
            }
            SqlTokKind::Semi if paren == 0 && compound == 0 => {
                if idx > start {
                    stmts.push(&toks[start..=idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() {
        stmts.push(&toks[start..]);
    }
    stmts
}

fn sql_clean_ident_part(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        raw[1..raw.len() - 1].replace("\"\"", "\"")
    } else if raw.len() >= 2 && raw.starts_with('`') && raw.ends_with('`') {
        raw[1..raw.len() - 1].replace("``", "`")
    } else {
        raw.to_owned()
    }
}

fn sql_read_obj_ref(src: &str, stmt: &[SqlTok], pos: usize) -> Option<(String, usize, usize)> {
    let first = stmt.get(pos)?;
    if !matches!(first.kind, SqlTokKind::Word | SqlTokKind::QuotedIdent) {
        return None;
    }
    let mut name = sql_clean_ident_part(&src[first.start..first.end]);
    let mut end_byte = first.end;
    let mut cur = pos + 1;
    while stmt.get(cur).is_some_and(|t| t.kind == SqlTokKind::Dot) {
        let Some(next) = stmt.get(cur + 1) else {
            break;
        };
        if !matches!(next.kind, SqlTokKind::Word | SqlTokKind::QuotedIdent) {
            break;
        }
        name.push('.');
        name.push_str(&sql_clean_ident_part(&src[next.start..next.end]));
        end_byte = next.end;
        cur += 2;
    }
    Some((name, end_byte, cur))
}

fn sql_skip_if_not_exists(src: &str, stmt: &[SqlTok], cur: usize) -> usize {
    if sql_is_kw(src, stmt.get(cur), "IF")
        && sql_is_kw(src, stmt.get(cur + 1), "NOT")
        && sql_is_kw(src, stmt.get(cur + 2), "EXISTS")
    {
        cur + 3
    } else {
        cur
    }
}

fn sql_skip_if_exists(src: &str, stmt: &[SqlTok], cur: usize) -> usize {
    if sql_is_kw(src, stmt.get(cur), "IF") && sql_is_kw(src, stmt.get(cur + 1), "EXISTS") {
        cur + 2
    } else {
        cur
    }
}

fn sql_trim_ws_before(src: &str, start: usize, mut end: usize) -> usize {
    let bytes = src.as_bytes();
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn sql_stmt_no_semi_end(stmt: &[SqlTok]) -> usize {
    let last = stmt.last().unwrap();
    if last.kind == SqlTokKind::Semi && stmt.len() >= 2 {
        stmt[stmt.len() - 2].end
    } else {
        last.end
    }
}

fn sql_parse_ddl(src: &str, stmt: &[SqlTok]) -> Option<SqlDdlEntry> {
    if stmt.is_empty() {
        return None;
    }
    let stmt_start = stmt[0].start;
    let stmt_end = stmt.last()?.end;
    let body_end = sql_stmt_no_semi_end(stmt);

    if sql_is_kw(src, stmt.first(), "ALTER") && sql_is_kw(src, stmt.get(1), "TABLE") {
        let mut cur = sql_skip_if_exists(src, stmt, 2);
        if sql_is_kw(src, stmt.get(cur), "ONLY") {
            cur += 1;
        }
        let (table_name, _, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let (signature_start, header_end) = match stmt.get(after_name) {
            Some(tok) if tok.kind != SqlTokKind::Semi => {
                let sig_start = tok.start;
                let line_break = src[sig_start..body_end]
                    .find('\n')
                    .map_or(body_end, |rel| sig_start + rel);
                let mut end = sql_trim_ws_before(src, sig_start, line_break);
                if end > sig_start && src.as_bytes()[end - 1] == b',' {
                    end = sql_trim_ws_before(src, sig_start, end - 1);
                }
                (sig_start, end.max(sig_start))
            }
            _ => (stmt_start, stmt_start),
        };
        return Some(SqlDdlEntry {
            name: format!("table {table_name}"),
            kind: "alter",
            bytes: stmt_start..stmt_end,
            signature_start,
            header_end,
        });
    }

    if !sql_is_kw(src, stmt.first(), "CREATE") {
        return None;
    }
    let mut cur = 1usize;
    if sql_is_kw(src, stmt.get(cur), "OR") && sql_is_kw(src, stmt.get(cur + 1), "REPLACE") {
        cur += 2;
    }
    if sql_is_kw(src, stmt.get(cur), "DEFINER")
        && stmt
            .get(cur + 1)
            .is_some_and(|t| &src[t.start..t.end] == "=")
    {
        cur += 2;
        if cur < stmt.len() {
            cur += 1;
        }
        if stmt.get(cur).is_some_and(|t| &src[t.start..t.end] == "@") {
            cur = (cur + 2).min(stmt.len());
        }
    }
    while stmt.get(cur).is_some_and(|t| {
        t.kind == SqlTokKind::Word
            && [
                "TEMP",
                "TEMPORARY",
                "UNLOGGED",
                "EXTERNAL",
                "RECURSIVE",
                "UNIQUE",
                "CONSTRAINT",
                "GLOBAL",
                "LOCAL",
            ]
            .iter()
            .any(|kw| src[t.start..t.end].eq_ignore_ascii_case(kw))
    }) {
        cur += 1;
    }

    if sql_is_kw(src, stmt.get(cur), "TABLE") {
        cur = sql_skip_if_not_exists(src, stmt, cur + 1);
        let (name, name_end, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let mut header_end = name_end;
        let mut paren = 0usize;
        for tok in &stmt[after_name..] {
            match tok.kind {
                SqlTokKind::LParen if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::LParen => paren += 1,
                SqlTokKind::RParen => paren = paren.saturating_sub(1),
                SqlTokKind::Word
                    if paren == 0 && src[tok.start..tok.end].eq_ignore_ascii_case("AS") =>
                {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Semi if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                _ => {}
            }
        }
        return Some(SqlDdlEntry {
            name,
            kind: "table",
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.clamp(stmt_start, body_end),
        });
    }

    if (sql_is_kw(src, stmt.get(cur), "MATERIALIZED") && sql_is_kw(src, stmt.get(cur + 1), "VIEW"))
        || sql_is_kw(src, stmt.get(cur), "VIEW")
    {
        let step = if sql_is_kw(src, stmt.get(cur), "MATERIALIZED") {
            2
        } else {
            1
        };
        cur = sql_skip_if_not_exists(src, stmt, cur + step);
        let (name, name_end, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let mut header_end = name_end;
        let mut paren = 0usize;
        for tok in &stmt[after_name..] {
            match tok.kind {
                SqlTokKind::LParen => paren += 1,
                SqlTokKind::RParen => paren = paren.saturating_sub(1),
                SqlTokKind::Word
                    if paren == 0 && src[tok.start..tok.end].eq_ignore_ascii_case("AS") =>
                {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Semi if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                _ => {}
            }
        }
        return Some(SqlDdlEntry {
            name,
            kind: "view",
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.clamp(stmt_start, body_end),
        });
    }

    if sql_is_kw(src, stmt.get(cur), "FUNCTION") || sql_is_kw(src, stmt.get(cur), "PROCEDURE") {
        let kind = if sql_is_kw(src, stmt.get(cur), "FUNCTION") {
            "function"
        } else {
            "procedure"
        };
        cur = sql_skip_if_not_exists(src, stmt, cur + 1);
        let (name, name_end, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let mut header_end = body_end;
        let mut paren = 0usize;
        for tok in &stmt[after_name..] {
            match tok.kind {
                SqlTokKind::LParen => paren += 1,
                SqlTokKind::RParen => paren = paren.saturating_sub(1),
                SqlTokKind::StringLit if paren == 0 && src[tok.start..tok.end].starts_with('$') => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Word
                    if paren == 0
                        && [
                            "AS",
                            "BEGIN",
                            "LANGUAGE",
                            "IMMUTABLE",
                            "STABLE",
                            "VOLATILE",
                            "STRICT",
                            "SECURITY",
                            "SET",
                            "COST",
                            "ROWS",
                            "DETERMINISTIC",
                        ]
                        .iter()
                        .any(|kw| src[tok.start..tok.end].eq_ignore_ascii_case(kw)) =>
                {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Semi if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                _ => {}
            }
        }
        return Some(SqlDdlEntry {
            name,
            kind,
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.max(name_end).clamp(stmt_start, body_end),
        });
    }

    if sql_is_kw(src, stmt.get(cur), "TRIGGER") {
        cur = sql_skip_if_not_exists(src, stmt, cur + 1);
        let (name, name_end, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let mut header_end = body_end;
        let mut paren = 0usize;
        for tok in &stmt[after_name..] {
            match tok.kind {
                SqlTokKind::LParen => paren += 1,
                SqlTokKind::RParen => paren = paren.saturating_sub(1),
                SqlTokKind::Word
                    if paren == 0
                        && ["FOR", "WHEN", "EXECUTE", "BEGIN"]
                            .iter()
                            .any(|kw| src[tok.start..tok.end].eq_ignore_ascii_case(kw)) =>
                {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Semi if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                _ => {}
            }
        }
        return Some(SqlDdlEntry {
            name,
            kind: "trigger",
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.max(name_end).clamp(stmt_start, body_end),
        });
    }

    if sql_is_kw(src, stmt.get(cur), "TYPE") {
        cur = sql_skip_if_not_exists(src, stmt, cur + 1);
        let (name, name_end, after_name) = sql_read_obj_ref(src, stmt, cur)?;
        let mut paren = 0usize;
        let mut is_enum = false;
        let mut first_lparen = None;
        for idx in after_name..stmt.len() {
            match stmt[idx].kind {
                SqlTokKind::LParen => {
                    if paren == 0 && first_lparen.is_none() {
                        first_lparen = Some(stmt[idx].start);
                    }
                    paren += 1;
                }
                SqlTokKind::RParen => paren = paren.saturating_sub(1),
                SqlTokKind::Word
                    if paren == 0
                        && sql_is_kw(src, stmt.get(idx), "AS")
                        && sql_is_kw(src, stmt.get(idx + 1), "ENUM") =>
                {
                    is_enum = true;
                }
                _ => {}
            }
        }
        let header_end = if is_enum
            && body_end.saturating_sub(stmt_start) <= 100
            && !src[stmt_start..body_end].contains('\n')
        {
            body_end
        } else if let Some(lparen) = first_lparen {
            sql_trim_ws_before(src, stmt_start, lparen)
        } else {
            body_end
        };
        return Some(SqlDdlEntry {
            name,
            kind: if is_enum { "enum" } else { "type" },
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.max(name_end).clamp(stmt_start, body_end),
        });
    }

    if sql_is_kw(src, stmt.get(cur), "INDEX") {
        cur += 1;
        if sql_is_kw(src, stmt.get(cur), "CONCURRENTLY") {
            cur += 1;
        }
        cur = sql_skip_if_not_exists(src, stmt, cur);
        let (name, after_head) = if sql_is_kw(src, stmt.get(cur), "ON") {
            let mut tbl_cur = cur + 1;
            if sql_is_kw(src, stmt.get(tbl_cur), "ONLY") {
                tbl_cur += 1;
            }
            let (table_name, _, next_idx) = sql_read_obj_ref(src, stmt, tbl_cur)?;
            (format!("on {table_name}"), next_idx)
        } else {
            let (idx_name, _, next_idx) = sql_read_obj_ref(src, stmt, cur)?;
            (idx_name, next_idx)
        };
        let mut header_end = body_end;
        let mut paren = 0usize;
        for tok in &stmt[after_head..] {
            match tok.kind {
                SqlTokKind::LParen => paren += 1,
                SqlTokKind::RParen => {
                    paren = paren.saturating_sub(1);
                    if paren == 0 {
                        header_end = tok.end;
                        break;
                    }
                }
                SqlTokKind::Word
                    if paren == 0
                        && ["WHERE", "INCLUDE", "WITH", "TABLESPACE"]
                            .iter()
                            .any(|kw| src[tok.start..tok.end].eq_ignore_ascii_case(kw)) =>
                {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                SqlTokKind::Semi if paren == 0 => {
                    header_end = sql_trim_ws_before(src, stmt_start, tok.start);
                    break;
                }
                _ => {}
            }
        }
        return Some(SqlDdlEntry {
            name,
            kind: "index",
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: header_end.clamp(stmt_start, body_end),
        });
    }

    if sql_is_kw(src, stmt.get(cur), "SCHEMA") {
        cur = sql_skip_if_not_exists(src, stmt, cur + 1);
        if sql_is_kw(src, stmt.get(cur), "AUTHORIZATION") {
            cur += 1;
        }
        let (name, name_end, _) = sql_read_obj_ref(src, stmt, cur)?;
        let line_end = src[stmt_start..body_end]
            .find('\n')
            .map_or(body_end, |rel| stmt_start + rel);
        return Some(SqlDdlEntry {
            name,
            kind: "schema",
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end: sql_trim_ws_before(src, stmt_start, line_end)
                .max(name_end)
                .clamp(stmt_start, body_end),
        });
    }

    None
}

fn scan_sql_ddl_entries(src: &str) -> Vec<SqlDdlEntry> {
    let toks = tokenize_sql(src);
    split_sql_ddl_statements(src, &toks)
        .into_iter()
        .filter_map(|stmt| sql_parse_ddl(src, stmt))
        .collect()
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

/// Collapses a raw declaration header into a clean single-line signature:
/// normalizes whitespace runs to a single space, removes redundant spaces
/// inside `(...)` and `[...]` (and multi-line generic `<...>`), removes spaces
/// before `,`, and drops trailing `,` before a whitespace-separated closing
/// `)`, `]`, or multi-line generic `>` while preserving compact single-element
/// tuples like `(T,)` and text inside string/char literals.
fn collapse_signature(raw: &str, is_rust: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut pending_ws = false;
    let mut pending_newline = false;
    let mut last_was_code_comma = false;
    // Stack of open generic `<` brackets: `true` when followed by a newline.
    let mut angle_stack: Vec<bool> = Vec::new();
    // Last non-whitespace character emitted outside a literal.
    let mut prev_code: Option<char> = None;

    while i < bytes.len() {
        let ch = raw[i..].chars().next().unwrap();

        if ch.is_whitespace() {
            pending_ws = true;
            if matches!(ch, '\n' | '\r') {
                pending_newline = true;
            }
            i += ch.len_utf8();
            continue;
        }

        // Rust raw strings: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
        if is_rust && let Some(end) = rust_raw_string_end(raw, i, prev_code, pending_ws) {
            if pending_ws && should_emit_space(&out, prev_code, pending_newline, &angle_stack) {
                out.push(' ');
            }
            push_literal_single_line(&mut out, &raw[i..end]);
            pending_ws = false;
            pending_newline = false;
            last_was_code_comma = false;
            prev_code = None;
            i = end;
            continue;
        }

        // Double-quoted strings across all languages.
        if ch == '"'
            && let Some(end) = quoted_literal_end(raw, i, b'"', true)
        {
            if pending_ws && should_emit_space(&out, prev_code, pending_newline, &angle_stack) {
                out.push(' ');
            }
            push_literal_single_line(&mut out, &raw[i..end]);
            pending_ws = false;
            pending_newline = false;
            last_was_code_comma = false;
            prev_code = None;
            i = end;
            continue;
        }

        // Single-quoted literals: Rust char literals (never lifetimes like `'a` / `'static`)
        // or non-Rust single-quoted strings (excluding apostrophes like `don't`).
        if ch == '\''
            && let Some(end) = if is_rust {
                rust_char_literal_end(raw, i)
            } else {
                non_rust_single_quote_end(raw, i, prev_code, pending_ws)
            }
        {
            if pending_ws && should_emit_space(&out, prev_code, pending_newline, &angle_stack) {
                out.push(' ');
            }
            push_literal_single_line(&mut out, &raw[i..end]);
            pending_ws = false;
            pending_newline = false;
            last_was_code_comma = false;
            prev_code = None;
            i = end;
            continue;
        }

        // Backtick literals (JS/TS template strings, Go raw strings, SQL identifiers).
        if !is_rust
            && ch == '`'
            && let Some(end) = quoted_literal_end(raw, i, b'`', true)
        {
            if pending_ws && should_emit_space(&out, prev_code, pending_newline, &angle_stack) {
                out.push(' ');
            }
            push_literal_single_line(&mut out, &raw[i..end]);
            pending_ws = false;
            pending_newline = false;
            last_was_code_comma = false;
            prev_code = None;
            i = end;
            continue;
        }

        let next_byte = bytes.get(i + ch.len_utf8()).copied();
        let closing_multiline_angle = ch == '>'
            && next_byte != Some(b'=')
            && !matches!(prev_code, Some('-' | '='))
            && pending_newline
            && angle_stack.last() == Some(&true);

        if (matches!(ch, ')' | ']') && pending_ws) || closing_multiline_angle {
            if last_was_code_comma {
                out.pop();
            }
            pending_ws = false;
            pending_newline = false;
        } else if ch == ',' && pending_ws {
            pending_ws = false;
            pending_newline = false;
        }

        if pending_ws && should_emit_space(&out, prev_code, pending_newline, &angle_stack) {
            out.push(' ');
        }

        if ch == '<'
            && !pending_ws
            && !matches!(
                prev_code,
                None | Some('<' | '=' | '!' | '-' | '+' | '*' | '/' | '&' | '|' | '^')
            )
            && !matches!(next_byte, Some(b'=' | b'<'))
        {
            angle_stack.push(whitespace_run_has_newline(&raw[i + 1..]));
        } else if ch == '>'
            && next_byte != Some(b'=')
            && !matches!(prev_code, Some('-' | '='))
            && !angle_stack.is_empty()
        {
            angle_stack.pop();
        }

        last_was_code_comma =
            ch == ',' && !out.is_empty() && !matches!(prev_code, Some('(' | '[' | '<' | ','));
        out.push(ch);
        prev_code = Some(ch);
        pending_ws = false;
        pending_newline = false;
        i += ch.len_utf8();
    }
    out
}

fn should_emit_space(
    out: &str,
    prev_code: Option<char>,
    pending_newline: bool,
    angle_stack: &[bool],
) -> bool {
    let suppress_after_open = matches!(prev_code, Some('(' | '['))
        || (prev_code == Some('<') && pending_newline && angle_stack.last() == Some(&true));
    !out.is_empty() && !suppress_after_open
}

fn whitespace_run_has_newline(rest: &str) -> bool {
    for ch in rest.chars() {
        if matches!(ch, '\n' | '\r') {
            return true;
        }
        if !ch.is_whitespace() {
            return false;
        }
    }
    false
}

fn push_literal_single_line(out: &mut String, lit: &str) {
    if !lit.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\t')) {
        out.push_str(lit);
        return;
    }
    let mut in_break = false;
    for ch in lit.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !in_break {
                out.push(' ');
                in_break = true;
            }
        } else if in_break && ch == ' ' {
            continue;
        } else {
            in_break = false;
            out.push(ch);
        }
    }
}

fn quoted_literal_end(raw: &str, start: usize, quote: u8, allow_escape: bool) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if allow_escape && b == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += raw[i..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        if b == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn rust_raw_string_end(
    raw: &str,
    start: usize,
    prev_code: Option<char>,
    pending_ws: bool,
) -> Option<usize> {
    if !pending_ws && prev_code.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut i = start;
    if matches!(bytes.get(i), Some(b'b' | b'c')) && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') {
        i += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let after_quote = i + 1;
            if after_quote + hashes <= bytes.len()
                && bytes[after_quote..after_quote + hashes]
                    .iter()
                    .all(|&b| b == b'#')
            {
                return Some(after_quote + hashes);
            }
        }
        i += 1;
    }
    None
}

fn rust_char_literal_end(raw: &str, start: usize) -> Option<usize> {
    let rest = raw.get(start + 1..)?;
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first == '\\' {
        let esc = chars.next()?;
        let mut after_esc = start + 2 + esc.len_utf8();
        match esc {
            'x' => {
                for _ in 0..2 {
                    let h = raw[after_esc..].chars().next()?;
                    if !h.is_ascii_hexdigit() {
                        return None;
                    }
                    after_esc += 1;
                }
            }
            'u' => {
                if raw.as_bytes().get(after_esc) != Some(&b'{') {
                    return None;
                }
                after_esc += 1;
                let close = raw[after_esc..].find('}')?;
                let inner = &raw[after_esc..after_esc + close];
                if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_') {
                    return None;
                }
                after_esc += close + 1;
            }
            _ => {}
        }
        (raw.as_bytes().get(after_esc) == Some(&b'\'')).then_some(after_esc + 1)
    } else if !matches!(first, '\'' | '\n' | '\r') {
        let after_ch = start + 1 + first.len_utf8();
        (raw.as_bytes().get(after_ch) == Some(&b'\'')).then_some(after_ch + 1)
    } else {
        None
    }
}

fn non_rust_single_quote_end(
    raw: &str,
    start: usize,
    prev_code: Option<char>,
    pending_ws: bool,
) -> Option<usize> {
    if !pending_ws && prev_code.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        let ident_start = raw[..start]
            .rfind(|c: char| !c.is_alphanumeric() && c != '_')
            .map_or(0, |idx| idx + raw[idx..].chars().next().unwrap().len_utf8());
        let prefix = &raw[ident_start..start];
        let is_py_prefix = matches!(prefix.len(), 1 | 2)
            && prefix
                .bytes()
                .all(|b| matches!(b.to_ascii_lowercase(), b'r' | b'b' | b'f' | b'u'));
        if !is_py_prefix {
            return None;
        }
    }
    quoted_literal_end(raw, start, b'\'', true)
}

/// Extracts `#[cfg(...)]` outer attributes from a Rust item's attribute/doc
/// prefix so platform- or feature-gated items with the same name remain
/// distinguishable in outlines without altering `entry.bytes` spans.
fn rust_cfg_prefix(prefix: &str) -> Option<String> {
    use proc_macro2::{Delimiter, TokenTree};
    if !prefix.contains("cfg") {
        return None;
    }
    let Ok(tokens) = prefix.parse::<proc_macro2::TokenStream>() else {
        return None;
    };
    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut cfgs = Vec::new();
    let mut i = 0;
    while let Some(TokenTree::Punct(hash)) = tokens.get(i)
        && hash.as_char() == '#'
        && let Some(TokenTree::Group(group)) = tokens.get(i + 1)
        && group.delimiter() == Delimiter::Bracket
    {
        let mut inner = group.stream().into_iter();
        if let Some(TokenTree::Ident(ident)) = inner.next()
            && ident == "cfg"
            && let Some(TokenTree::Group(parens)) = inner.next()
            && parens.delimiter() == Delimiter::Parenthesis
            && inner.next().is_none()
        {
            let start = hash.span().byte_range().start;
            let end = group.span_close().byte_range().end;
            if let Some(raw_attr) = prefix.get(start..end) {
                let compact = collapse_signature(raw_attr, true);
                if !compact.is_empty() {
                    cfgs.push(compact);
                }
            }
        }
        i += 2;
    }
    if cfgs.is_empty() {
        None
    } else {
        Some(clipped(&cfgs.join(" "), 100))
    }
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
    let path = Path::new(file);
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "terragrunt.hcl" | ".terraform.lock.hcl" | "terraform.lock.hcl"
            )
        })
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tfvars"))
}

fn is_structured_config_file(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "json"
                    | "jsonc"
                    | "json5"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "hcl"
                    | "tf"
                    | "tofu"
                    | "tfvars"
            )
        })
}

/// Mask MDX-only ESM `import`/`export` statements, JSX comments `{/* ... */}`,
/// multi-line JSX expression blocks, multi-line JSX opening tags, and matched
/// JSX component blocks to blank lines while preserving 1-to-1 line indices so
/// `justless_core::markdown::outline_blocks` extracts frontmatter, headings,
/// fenced code blocks, and tables without false headings or corrupted spans.
fn mask_mdx_lines<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut masked = lines.to_vec();
    let fm_end = mdx_front_matter_end(lines);
    let mut fence: Option<(u8, usize)> = None;
    let mut idx = fm_end;

    while idx < lines.len() {
        let raw = lines[idx].strip_suffix('\r').unwrap_or(lines[idx]);
        if let Some((marker, width)) = fence {
            if mdx_closes_fence(raw, marker, width) {
                fence = None;
            }
            idx += 1;
            continue;
        }
        if let Some(opened) = mdx_opens_fence(raw) {
            fence = Some(opened);
            idx += 1;
            continue;
        }
        let indent = raw.bytes().take_while(|&b| b == b' ').count();
        if indent > 3 {
            idx += 1;
            continue;
        }
        let rest = &raw[indent..];

        if is_mdx_esm_start(rest) {
            let end = mdx_scan_esm_end(lines, idx);
            for slot in &mut masked[idx..=end] {
                *slot = "";
            }
            idx = end + 1;
            continue;
        }

        if rest.starts_with('{') {
            if let Some((end, after_close)) = mdx_scan_brace_block(lines, idx, indent) {
                if rest.starts_with("{/*") || end > idx || after_close.trim().is_empty() {
                    for slot in &mut masked[idx..=end] {
                        *slot = "";
                    }
                    idx = end + 1;
                    continue;
                }
            } else if rest.starts_with("{/*") {
                masked[idx] = "";
                idx += 1;
                continue;
            }
        }

        if rest.starts_with('<')
            && !rest.starts_with("<!--")
            && !rest.starts_with("<!")
            && !rest.starts_with("<?")
            && let Some(tag_name) = mdx_open_tag_name(rest)
            && let Some((tag_end_line, tag_end_col, self_closing)) =
                mdx_scan_jsx_open_tag(lines, idx, indent)
        {
            let tail = lines[tag_end_line]
                .strip_suffix('\r')
                .unwrap_or(lines[tag_end_line])
                .get(tag_end_col..)
                .unwrap_or_default();
            if self_closing || is_mdx_html_void(tag_name) {
                if tag_end_line > idx || tail.trim().is_empty() {
                    for slot in &mut masked[idx..=tag_end_line] {
                        *slot = "";
                    }
                    idx = tag_end_line + 1;
                    continue;
                }
            } else if let Some(after_same_line_close) = mdx_closes_tag_on_line(tail, tag_name) {
                if tag_end_line > idx || after_same_line_close.trim().is_empty() {
                    for slot in &mut masked[idx..=tag_end_line] {
                        *slot = "";
                    }
                    idx = tag_end_line + 1;
                    continue;
                }
            } else if let Some(close_line) =
                mdx_find_matching_close_tag(lines, tag_end_line + 1, tag_name)
            {
                for slot in &mut masked[idx..=close_line] {
                    *slot = "";
                }
                idx = close_line + 1;
                continue;
            } else if tag_end_line > idx {
                for slot in &mut masked[idx..=tag_end_line] {
                    *slot = "";
                }
                idx = tag_end_line + 1;
                continue;
            }
        }

        idx += 1;
    }
    masked
}

fn mdx_front_matter_end(lines: &[&str]) -> usize {
    fn trimmed(s: &str) -> &str {
        s.trim_end_matches([' ', '\t', '\r'])
    }
    let opens = lines
        .first()
        .is_some_and(|first| trimmed(first).trim_start_matches('\u{feff}') == "---")
        && lines.get(1).is_some_and(|next| !trimmed(next).is_empty());
    if !opens {
        return 0;
    }
    lines[1..]
        .iter()
        .position(|line| matches!(trimmed(line), "---" | "..."))
        .map_or(0, |closing| closing + 2)
}

fn mdx_opens_fence(raw: &str) -> Option<(u8, usize)> {
    let indent = raw.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &raw[indent..];
    let marker = *rest.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = rest.bytes().take_while(|&b| b == marker).count();
    (width >= 3 && !(marker == b'`' && rest[width..].contains('`'))).then_some((marker, width))
}

fn mdx_closes_fence(raw: &str, marker: u8, width: usize) -> bool {
    let indent = raw.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &raw[indent..];
    let run = rest.bytes().take_while(|&b| b == marker).count();
    run >= width && rest[run..].bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn is_mdx_esm_start(rest: &str) -> bool {
    if let Some(after) = rest.strip_prefix("import") {
        let trimmed = after.trim_start_matches([' ', '\t']);
        if trimmed.len() == after.len()
            && !matches!(after.as_bytes().first(), Some(b'{' | b'*' | b'"' | b'\''))
        {
            return false;
        }
        if trimmed.starts_with(['{', '*', '"', '\'']) {
            return true;
        }
        if trimmed
            .strip_prefix("type")
            .is_some_and(|r| r.starts_with([' ', '\t', '{', '*']))
        {
            return true;
        }
        let ident_len = trimmed
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
            .count();
        if ident_len > 0 {
            let tail = trimmed[ident_len..].trim_start_matches([' ', '\t']);
            return tail.starts_with(',')
                || tail
                    .strip_prefix("from")
                    .is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t', '"', '\'']));
        }
        return false;
    }
    if let Some(after) = rest.strip_prefix("export") {
        let trimmed = after.trim_start_matches([' ', '\t']);
        if trimmed.len() == after.len() && !matches!(after.as_bytes().first(), Some(b'{' | b'*')) {
            return false;
        }
        if trimmed.starts_with(['{', '*']) {
            return true;
        }
        return [
            "default",
            "const",
            "let",
            "var",
            "function",
            "async",
            "class",
            "type",
            "interface",
        ]
        .iter()
        .any(|kw| {
            trimmed
                .strip_prefix(kw)
                .is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t', '(', '{', '<']))
        });
    }
    false
}

fn mdx_scan_esm_end(lines: &[&str], start: usize) -> usize {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_block_comment = false;
    let mut in_template = false;

    for (line_idx, raw_line) in lines.iter().enumerate().skip(start) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let b = line.as_bytes();
        let mut i = 0;
        let mut code_end = b.len();

        while i < b.len() {
            if in_block_comment {
                if b[i..].starts_with(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_template {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'`' {
                    in_template = false;
                }
                i += 1;
                continue;
            }
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    code_end = i;
                    break;
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    i += 2;
                }
                b'"' | b'\'' => {
                    let q = b[i];
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' {
                            i += 2;
                        } else if b[i] == q {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'`' => {
                    in_template = true;
                    i += 1;
                }
                b'(' => {
                    paren += 1;
                    i += 1;
                }
                b')' => {
                    paren = paren.saturating_sub(1);
                    i += 1;
                }
                b'[' => {
                    bracket += 1;
                    i += 1;
                }
                b']' => {
                    bracket = bracket.saturating_sub(1);
                    i += 1;
                }
                b'{' => {
                    brace += 1;
                    i += 1;
                }
                b'}' => {
                    brace = brace.saturating_sub(1);
                    i += 1;
                }
                _ => i += 1,
            }
        }

        if paren == 0 && bracket == 0 && brace == 0 && !in_block_comment && !in_template {
            let trimmed = line[..code_end].trim_end();
            let continues = trimmed.ends_with(['=', ',', '\\'])
                || trimmed.ends_with("=>")
                || trimmed.ends_with(" from")
                || trimmed == "import"
                || trimmed == "export"
                || trimmed == "export default";
            if !continues {
                return line_idx;
            }
        }
    }
    // Fail open if an ESM block is unclosed by EOF: mask only the opening line.
    start
}

fn mdx_scan_brace_block<'a>(
    lines: &[&'a str],
    start: usize,
    start_col: usize,
) -> Option<(usize, &'a str)> {
    let mut depth = 0usize;
    let mut in_block_comment = false;
    let mut in_template = false;

    for (line_idx, raw_line) in lines.iter().enumerate().skip(start) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let b = line.as_bytes();
        let mut i = if line_idx == start { start_col } else { 0 };
        while i < b.len() {
            if in_block_comment {
                if b[i..].starts_with(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_template {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'`' {
                    in_template = false;
                }
                i += 1;
                continue;
            }
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => break,
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    i += 2;
                }
                b'"' | b'\'' => {
                    let q = b[i];
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' {
                            i += 2;
                        } else if b[i] == q {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'`' => {
                    in_template = true;
                    i += 1;
                }
                b'{' => {
                    depth += 1;
                    i += 1;
                }
                b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    if depth == 0 {
                        return Some((line_idx, &line[i..]));
                    }
                }
                _ => i += 1,
            }
        }
    }
    None
}

fn mdx_open_tag_name(rest: &str) -> Option<&str> {
    let after = rest.strip_prefix('<')?;
    if after.starts_with('>') {
        return Some("");
    }
    let first = *after.as_bytes().first()?;
    if !(first.is_ascii_alphabetic() || matches!(first, b'_' | b'$')) {
        return None;
    }
    let end = after
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.' | b'-' | b':')))
        .unwrap_or(after.len());
    let next = after.as_bytes().get(end).copied();
    if next.is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/')) {
        Some(&after[..end])
    } else {
        None
    }
}

fn mdx_scan_jsx_open_tag(
    lines: &[&str],
    start: usize,
    start_col: usize,
) -> Option<(usize, usize, bool)> {
    let mut brace_depth = 0usize;
    let mut in_block_comment = false;
    let mut in_template = false;
    let mut quote: Option<u8> = None;
    let mut prev_slash = false;

    for (line_idx, raw_line) in lines.iter().enumerate().skip(start) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let b = line.as_bytes();
        let mut i = if line_idx == start { start_col + 1 } else { 0 };
        while i < b.len() {
            if let Some(q) = quote {
                if b[i] == b'\\' && brace_depth > 0 {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if in_block_comment {
                if b[i..].starts_with(b"*/") {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_template {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'`' {
                    in_template = false;
                }
                i += 1;
                continue;
            }
            if brace_depth > 0 {
                match b[i] {
                    b'/' if b.get(i + 1) == Some(&b'/') => break,
                    b'/' if b.get(i + 1) == Some(&b'*') => {
                        in_block_comment = true;
                        i += 2;
                    }
                    b'"' | b'\'' => {
                        quote = Some(b[i]);
                        i += 1;
                    }
                    b'`' => {
                        in_template = true;
                        i += 1;
                    }
                    b'{' => {
                        brace_depth += 1;
                        i += 1;
                    }
                    b'}' => {
                        brace_depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
                continue;
            }
            match b[i] {
                b'"' | b'\'' => {
                    quote = Some(b[i]);
                    prev_slash = false;
                    i += 1;
                }
                b'{' => {
                    brace_depth = 1;
                    prev_slash = false;
                    i += 1;
                }
                b'/' => {
                    prev_slash = true;
                    i += 1;
                }
                b'>' => {
                    return Some((line_idx, i + 1, prev_slash));
                }
                b if b.is_ascii_whitespace() => {
                    i += 1;
                }
                _ => {
                    prev_slash = false;
                    i += 1;
                }
            }
        }
    }
    None
}

fn is_mdx_html_void(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn mdx_closes_tag_on_line<'a>(tail: &'a str, tag_name: &str) -> Option<&'a str> {
    let close_pat = format!("</{tag_name}>");
    let open_prefix = if tag_name.is_empty() {
        "<>".to_owned()
    } else {
        format!("<{tag_name}")
    };
    let mut depth = 1usize;
    let mut pos = 0;
    let b = tail.as_bytes();
    while pos < b.len() {
        if tail[pos..].starts_with(&close_pat) {
            depth -= 1;
            pos += close_pat.len();
            if depth == 0 {
                return Some(&tail[pos..]);
            }
        } else if tail[pos..].starts_with(&open_prefix) {
            let after = pos + open_prefix.len();
            let valid_open = tag_name.is_empty()
                || b.get(after)
                    .is_none_or(|&c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'));
            if valid_open {
                let rest = &tail[after..];
                let self_closed = rest
                    .find('>')
                    .is_some_and(|gt| rest[..gt].trim_end().ends_with('/'));
                if !self_closed {
                    depth += 1;
                }
                pos = after;
            } else {
                pos += 1;
            }
        } else {
            pos += 1;
        }
    }
    None
}

fn mdx_find_matching_close_tag(lines: &[&str], start: usize, tag_name: &str) -> Option<usize> {
    let close_pat = format!("</{tag_name}>");
    let open_prefix = if tag_name.is_empty() {
        "<>".to_owned()
    } else {
        format!("<{tag_name}")
    };
    let mut depth = 1usize;
    let mut fence: Option<(u8, usize)> = None;

    for (line_idx, raw_line) in lines.iter().enumerate().skip(start) {
        let raw = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((marker, width)) = fence {
            if mdx_closes_fence(raw, marker, width) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = mdx_opens_fence(raw) {
            fence = Some(opened);
            continue;
        }
        let mut pos = 0;
        let b = raw.as_bytes();
        while pos < b.len() {
            if raw[pos..].starts_with(&close_pat) {
                depth -= 1;
                pos += close_pat.len();
                if depth == 0 {
                    return Some(line_idx);
                }
            } else if raw[pos..].starts_with(&open_prefix) {
                let after = pos + open_prefix.len();
                let valid_open = tag_name.is_empty()
                    || b.get(after)
                        .is_none_or(|&c| c.is_ascii_whitespace() || matches!(c, b'>' | b'/'));
                if valid_open {
                    // Skip self-closing `<Tag ... />` on the same line.
                    let rest = &raw[after..];
                    let self_closed = rest
                        .find('>')
                        .is_some_and(|gt| rest[..gt].trim_end().ends_with('/'));
                    if !self_closed {
                        depth += 1;
                    }
                    pos = after;
                } else {
                    pos += 1;
                }
            } else {
                pos += 1;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_signature_collapsing_cleans_delimiters_without_mangling_literals_or_tuples() {
        // Multi-line Rust method parameters and return type.
        assert_eq!(
            collapse_signature(
                "pub fn resolve(\n    &self,\n    selector: &str,\n    revision: Option<&str>,\n    guarded: bool,\n) -> Result<Range<usize>>",
                true,
            ),
            "pub fn resolve(&self, selector: &str, revision: Option<&str>, guarded: bool) -> Result<Range<usize>>"
        );

        // Multi-line Rust generics, lifetimes (`'a`), nested multi-line generics,
        // and compact single-element tuple `(T,)` preservation.
        assert_eq!(
            collapse_signature(
                "pub fn build<\n    'a,\n    T: Clone + 'a,\n>(\n    x: &'a (T,),\n    arr: [\n        u8;\n        4\n    ],\n) -> Result<\n    Vec<\n        (T,),\n    >,\n    Error,\n>",
                true,
            ),
            "pub fn build<'a, T: Clone + 'a>(x: &'a (T,), arr: [u8; 4]) -> Result<Vec<(T,)>, Error>"
        );

        // Quoted strings, Rust raw strings, char literals, comparison operators,
        // arrows, closure pipes, and empty delimiters remain intact.
        assert_eq!(
            collapse_signature("const X: &str = \"( foo , )\";", true),
            "const X: &str = \"( foo , )\";"
        );
        assert_eq!(
            collapse_signature("const R: &str = r#\"[ a , b , ]\"#;", true),
            "const R: &str = r#\"[ a , b , ]\"#;"
        );
        assert_eq!(
            collapse_signature("const C: char = '('; const D: char = '\\'';", true),
            "const C: char = '('; const D: char = '\\'';"
        );
        assert_eq!(
            collapse_signature(
                "const CMP: bool = a < b && c > d && e <= f && g >= h;",
                true
            ),
            "const CMP: bool = a < b && c > d && e <= f && g >= h;"
        );
        assert_eq!(
            collapse_signature(
                "fn apply<F: Fn(usize) -> bool>(f: F) -> impl FnOnce() -> ()",
                true
            ),
            "fn apply<F: Fn(usize) -> bool>(f: F) -> impl FnOnce() -> ()"
        );
        assert_eq!(
            collapse_signature("const F: fn(i32) -> i32 = |x| x + 1;", true),
            "const F: fn(i32) -> i32 = |x| x + 1;"
        );
        assert_eq!(
            collapse_signature("fn spaced( a: i32 , b: i32 , ) -> (   )", true),
            "fn spaced(a: i32, b: i32) -> ()"
        );
        assert_eq!(
            collapse_signature("const ARR: [u8; 2] = [\n    1,\n    2,\n];", true),
            "const ARR: [u8; 2] = [1, 2];"
        );
        assert_eq!(
            collapse_signature("fn tuple_ret(x: (i32,)) -> (i32,)", true),
            "fn tuple_ret(x: (i32,)) -> (i32,)"
        );

        // End-to-end Rust Snapshot outline, window, skeleton, and `--match`.
        let rs = concat!(
            "pub fn resolve(\n",
            "    &self,\n",
            "    selector: &str,\n",
            "    guarded: bool,\n",
            ") -> (\n",
            "    usize,\n",
            "    (u8,),\n",
            ") {\n",
            "    (selector.len(), (u8::from(guarded),))\n",
            "}\n\n",
            "const MSG: &str = \"( foo , )\";\n",
        );
        let mut rs_snap = Snapshot::from_text("src/lib.rs", rs.into());
        rs_snap.index("src/lib.rs").unwrap();
        let page = rs_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            page.contains(
                "#1 L1-10 function resolve  pub fn resolve(&self, selector: &str, guarded: bool) -> (usize, (u8,))\n"
            ),
            "{page}"
        );
        assert!(
            page.contains("#2 L12-12 constant MSG  const MSG: &str = \"( foo , )\";\n"),
            "{page}"
        );
        let matched = rs_snap
            .page("resolve(&self", None, 40, 4096)
            .unwrap()
            .display();
        assert!(matched.contains("#1 L1-10 function resolve"), "{matched}");

        // End-to-end TypeScript multi-line function with single-quoted default,
        // multi-line arrow callback, and multi-line Promise<...> return.
        let ts = concat!(
            "export async function fetchOrders(\n",
            "  page: number,\n",
            "  label: string = '( foo , )',\n",
            "  cb: (\n",
            "    n: number,\n",
            "  ) => boolean,\n",
            "): Promise<\n",
            "  Array<Order>,\n",
            "> {\n",
            "  return [];\n",
            "}\n",
        );
        let mut ts_snap = Snapshot::from_text("src/orders.ts", ts.into());
        ts_snap.index("src/orders.ts").unwrap();
        let ts_page = ts_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            ts_page.contains(
                "#1 L1-11 function fetchOrders  export async (page: number, label: string = '( foo , )', cb: (n: number) => boolean): Promise<Array<Order>>\n"
            ),
            "{ts_page}"
        );

        // End-to-end Python multi-line def preserving default strings, raw string,
        // apostrophes in comments, and compact single-element `tuple[int,]`.
        let py = concat!(
            "def compute(\n",
            "    items: list[\n",
            "        str,\n",
            "    ],\n",
            "    label: str = \"( foo , )\",\n",
            "    raw: str = r'[ a , ]',\n",
            ") -> tuple[int,]:\n",
            "    return (len(items),)\n",
        );
        let mut py_snap = Snapshot::from_text("app.py", py.into());
        py_snap.index("app.py").unwrap();
        let py_page = py_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            py_page.contains(
                "#1 L1-8 function compute  (items: list[str], label: str = \"( foo , )\", raw: str = r'[ a , ]') -> tuple[int,]:\n"
            ),
            "{py_page}"
        );
        // Non-Rust English apostrophe must not open a string literal.
        assert_eq!(
            collapse_signature("def f(\n    # don't drop\n    x: int,\n):", false),
            "def f(# don't drop x: int):"
        );
    }

    #[test]
    fn rust_outline_surfaces_cfg_attributes_and_preserves_exact_spans_and_test_folding() {
        let unix_exec = concat!(
            "/// Handles — unicode … docs mentioning #[cfg(windows)].\n",
            "#[inline]\n",
            "#[cfg(unix)]\n",
            "#[must_use]\n",
            "fn executable(path: &Path) -> bool {\n",
            "    true\n",
            "}",
        );
        let other_exec = concat!(
            "#[cfg(not(unix))]\n",
            "fn executable(path: &Path) -> bool {\n",
            "    false\n",
            "}",
        );
        let proxy_on = concat!(
            "#[cfg(feature = \"proxy\")]\n",
            "fn proxy_has_requests(since: u64) -> bool {\n",
            "    since > 0\n",
            "}",
        );
        let proxy_off = concat!(
            "#[cfg(not(feature = \"proxy\"))]\n",
            "fn proxy_has_requests(_since: u64) -> bool {\n",
            "    false\n",
            "}",
        );
        let multiline_cfg = concat!(
            "#[cfg(all(\n",
            "    unix,\n",
            "    not(target_os = \"macos\"),\n",
            "))]\n",
            "#[cfg(feature = \"tls\")]\n",
            "fn stacked() {}",
        );
        let cfg_attr_only = concat!(
            "#[cfg_attr(test, allow(dead_code))]\n",
            "fn plain_helper() {}",
        );
        let unix_handle = "#[cfg(unix)]\nstruct Handle {\n    fd: i32,\n}";
        let other_handle = "#[cfg(not(unix))]\npub struct Handle {\n    raw: usize,\n}";
        let tests_mod = concat!(
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn checks() {}\n",
            "}",
        );
        let src = format!(
            "{unix_exec}\n\n{other_exec}\n\n{proxy_on}\n\n{proxy_off}\n\n{multiline_cfg}\n\n{cfg_attr_only}\n\n{unix_handle}\n\n{other_handle}\n\n{tests_mod}\n"
        );

        let mut snap = Snapshot::from_text("src/platform.rs", src);
        snap.index("src/platform.rs").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 8192).unwrap().display();

        // Both platform and feature twins are unambiguously tagged in the outline.
        assert!(
            page.contains(
                "#1 L1-7 function executable  #[cfg(unix)] fn executable(path: &Path) -> bool\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "#2 L9-12 function executable  #[cfg(not(unix))] fn executable(path: &Path) -> bool\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "#3 L14-17 function proxy_has_requests  #[cfg(feature = \"proxy\")] fn proxy_has_requests(since: u64) -> bool\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "#4 L19-22 function proxy_has_requests  #[cfg(not(feature = \"proxy\"))] fn proxy_has_requests(_since: u64) -> bool\n"
            ),
            "{page}"
        );
        // Multi-line and stacked `#[cfg(...)]` attributes collapse cleanly.
        assert!(
            page.contains(
                "#5 L24-29 function stacked  #[cfg(all(unix, not(target_os = \"macos\")))] #[cfg(feature = \"tls\")] fn stacked()\n"
            ),
            "{page}"
        );
        // `#[cfg_attr(...)]` and doc-comment `#[cfg(...)]` mentions do NOT leak.
        assert!(
            page.contains("#6 L31-32 function plain_helper  fn plain_helper()\n"),
            "{page}"
        );
        assert!(!page.contains("cfg(windows)"), "{page}");
        // Plain and `pub` structs keep their `#[cfg(...)]` disambiguation.
        assert!(
            page.contains("#7 L34-37 struct Handle  #[cfg(unix)]\n"),
            "{page}"
        );
        assert!(
            page.contains("#8 L39-42 struct Handle  #[cfg(not(unix))] pub struct Handle\n"),
            "{page}"
        );
        // `#[cfg(test)] mod tests` shows `#[cfg(test)]` in `page` while still folding in `skeleton_rows`.
        assert!(
            page.contains("#9 L44-48 module tests  #[cfg(test)] mod tests\n"),
            "{page}"
        );
        let skeleton: String = snap
            .skeleton_rows("")
            .into_iter()
            .map(|r| r.display())
            .collect();
        assert!(
            skeleton.contains("#9 L44-48 module tests  (1 inner)\n"),
            "{skeleton}"
        );
        assert!(!skeleton.contains("tests::checks"), "{skeleton}");

        // Exact `expand` byte spans remain completely untouched (including docs & attributes).
        let span1 = snap.resolve(&format!("{rev}#1"), None, true).unwrap();
        assert_eq!(&snap.text[span1], unix_exec);
        let span2 = snap.resolve(&format!("{rev}#2"), None, true).unwrap();
        assert_eq!(&snap.text[span2], other_exec);
        let span5 = snap.resolve(&format!("{rev}#5"), None, true).unwrap();
        assert_eq!(&snap.text[span5], multiline_cfg);
        let span9 = snap.resolve(&format!("{rev}#9"), None, true).unwrap();
        assert_eq!(&snap.text[span9], tests_mod);
    }

    #[test]
    fn structured_config_outlines_strip_bare_opening_delimiters_only() {
        // JSON root array: multi-line `{` and `[` items lose bare opening delimiters,
        // while scalars, empty `{}`/`[]`, and inline `{ "a": 1 }` stay intact.
        let json_arr = concat!(
            "[\n",
            "  {\n",
            "    \"name\": \"first\",\n",
            "    \"value\": 1\n",
            "  },\n",
            "  [\n",
            "    \"a\",\n",
            "    \"b\"\n",
            "  ],\n",
            "  {},\n",
            "  [],\n",
            "  { \"a\": 1 },\n",
            "  \"foo\",\n",
            "  42,\n",
            "  true\n",
            "]\n",
        );
        let mut json_snap = Snapshot::from_text("items.json", json_arr.into());
        json_snap.index("items.json").unwrap();
        let rev = json_snap.revision.clone();
        let page = json_snap.page("", None, 40, 4096).unwrap().display();
        assert!(page.contains("#1 L2-5 item first\n"), "{page}");
        assert!(page.contains("#2 L6-9 item [1]\n"), "{page}");
        assert!(page.contains("#3 L10-10 item [2]  {},\n"), "{page}");
        assert!(page.contains("#4 L11-11 item [3]  [],\n"), "{page}");
        assert!(
            page.contains("#5 L12-12 item [4]  { \"a\": 1 },\n"),
            "{page}"
        );
        assert!(page.contains("#6 L13-13 item [5]  \"foo\",\n"), "{page}");
        assert!(page.contains("#7 L14-14 item [6]  42,\n"), "{page}");
        assert!(page.contains("#8 L15-15 item [7]  true\n"), "{page}");
        assert!(!page.contains("  {\n"), "{page}");
        assert!(!page.contains("  [\n"), "{page}");
        // Exact byte spans for `expand` remain untouched.
        let span1 = json_snap.resolve(&format!("{rev}#1"), None, true).unwrap();
        assert_eq!(
            &json_snap.text[span1],
            "  {\n    \"name\": \"first\",\n    \"value\": 1\n  },\n"
        );
        // `window` and `skeleton_rows` apply the same slimming.
        let win = json_snap.window(1, 16).expect("json window").display(true);
        assert!(win.contains("#1 L2-5 item first\n"), "{win}");
        assert!(win.contains("#2 L6-9 item [1]\n"), "{win}");
        assert!(win.contains("#3 L10-10 item [2]  {},\n"), "{win}");
        let skel: String = json_snap
            .skeleton_rows("")
            .into_iter()
            .map(|r| r.display())
            .collect();
        assert!(skel.contains("#1 L2-5 item first\n"), "{skel}");
        assert!(skel.contains("#2 L6-9 item [1]\n"), "{skel}");

        // JSONC array: bare `{` stripped, commented `{ // note` kept, empty `{}` kept.
        let jsonc = concat!(
            "[\n",
            "  {\n",
            "    \"name\": \"plain\",\n",
            "    \"ok\": true\n",
            "  },\n",
            "  { // keep comment\n",
            "    \"name\": \"commented\",\n",
            "    \"ok\": false\n",
            "  },\n",
            "  {}\n",
            "]\n",
        );
        let mut jsonc_snap = Snapshot::from_text("rules.jsonc", jsonc.into());
        jsonc_snap.index("rules.jsonc").unwrap();
        let jsonc_page = jsonc_snap.page("", None, 40, 4096).unwrap().display();
        assert!(jsonc_page.contains("#1 L2-5 item plain\n"), "{jsonc_page}");
        assert!(
            jsonc_page.contains("#2 L6-9 item commented  { // keep comment\n"),
            "{jsonc_page}"
        );
        assert!(
            jsonc_page.contains("#3 L10-10 item [2]  {}\n"),
            "{jsonc_page}"
        );

        // YAML multi-doc flow blocks starting with bare `{` / `[` strip the lone
        // delimiter while regular scalar and empty-collection keys stay intact.
        let yaml = concat!(
            "---\n",
            "{\n",
            "  \"a\": 1\n",
            "}\n",
            "---\n",
            "[\n",
            "  1,\n",
            "  2\n",
            "]\n",
            "---\n",
            "name: demo\n",
            "empty_map: {}\n",
            "empty_list: []\n",
        );
        let mut yaml_snap = Snapshot::from_text("flow.yaml", yaml.into());
        yaml_snap.index("flow.yaml").unwrap();
        let yaml_page = yaml_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            yaml_page.contains("#1 L1-4 document doc-1\n"),
            "{yaml_page}"
        );
        assert!(
            yaml_page.contains("#2 L5-9 document doc-2\n"),
            "{yaml_page}"
        );
        assert!(
            yaml_page.contains("#3 L10-13 document demo  name: demo\n"),
            "{yaml_page}"
        );

        let yaml_single = "name: demo\nport: 8080\nenabled: true\n";
        let mut yaml_single_snap = Snapshot::from_text("cfg.yml", yaml_single.into());
        yaml_single_snap.index("cfg.yml").unwrap();
        let yaml_single_page = yaml_single_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            yaml_single_page.contains("#1 L1-1 key name  name: demo\n"),
            "{yaml_single_page}"
        );
        assert!(
            yaml_single_page.contains("#2 L2-2 key port  port: 8080\n"),
            "{yaml_single_page}"
        );
        assert!(
            yaml_single_page.contains("#3 L3-3 key enabled  enabled: true\n"),
            "{yaml_single_page}"
        );

        // Direct `slim_signature` verification across all structured config formats
        // (JSON, JSONC, YAML, TOML, HCL): multi-line bare `{`/`[` are stripped while
        // empty `{}`/`[]`, inline objects, scalars, and single-line entries stay intact.
        for file in [
            "a.json", "a.jsonc", "a.json5", "a.yaml", "a.yml", "a.toml", "a.hcl", "a.tf",
            "a.tfvars",
        ] {
            let mut snap = Snapshot::from_text(file, "{\n  \"a\": 1\n}\n".into());
            snap.is_structured_config = is_structured_config_file(file);
            let multi = Entry {
                name: "x".into(),
                kind: "item".into(),
                bytes: 0..snap.text.len(),
                signature_start: 0,
                header_end: 1,
            };
            assert_eq!(snap.slim_signature(&multi, "{".into()), "", "{file}");
            assert_eq!(snap.slim_signature(&multi, "[".into()), "", "{file}");
            assert_eq!(snap.slim_signature(&multi, "{}".into()), "{}", "{file}");
            assert_eq!(snap.slim_signature(&multi, "[]".into()), "[]", "{file}");
            assert_eq!(
                snap.slim_signature(&multi, "{ \"a\": 1 }".into()),
                "{ \"a\": 1 }",
                "{file}"
            );
            assert_eq!(
                snap.slim_signature(&multi, "\"foo\"".into()),
                "\"foo\"",
                "{file}"
            );
            let single = Entry {
                name: "x".into(),
                kind: "item".into(),
                bytes: 0..1,
                signature_start: 0,
                header_end: 1,
            };
            assert_eq!(snap.slim_signature(&single, "{".into()), "{", "{file}");
        }

        // TOML and HCL outlines keep normal signatures and empty values intact.
        let toml = "[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1\"\n";
        let mut toml_snap = Snapshot::from_text("Cargo.toml", toml.into());
        toml_snap.index("Cargo.toml").unwrap();
        let toml_page = toml_snap.page("", None, 40, 4096).unwrap().display();
        assert!(toml_page.contains("#1 L1-3 table package\n"), "{toml_page}");
        assert!(
            toml_page.contains("#2 L4-5 table dependencies\n"),
            "{toml_page}"
        );

        // `.tfvars` is strictly keys-only (ZERO value bytes), while non-secret HCL configs
        // such as `terragrunt.hcl` keep empty `{}`/`[]` and scalar signatures intact.
        let tfvars = "tags = {}\nports = []\nenv = \"prod\"\n";
        let mut tfvars_snap = Snapshot::from_text("prod.tfvars", tfvars.into());
        tfvars_snap.index("prod.tfvars").unwrap();
        let tfvars_page = tfvars_snap.page("", None, 40, 4096).unwrap().display();
        assert!(tfvars_page.contains("var tags\n"), "{tfvars_page}");
        assert!(tfvars_page.contains("var ports\n"), "{tfvars_page}");
        assert!(tfvars_page.contains("var env\n"), "{tfvars_page}");
        assert!(!tfvars_page.contains("prod"), "{tfvars_page}");

        let tg = "tags = {}\nports = []\nenv = \"prod\"\n";
        let mut hcl_snap = Snapshot::from_text("terragrunt.hcl", tg.into());
        hcl_snap.index("terragrunt.hcl").unwrap();
        let hcl_page = hcl_snap.page("", None, 40, 4096).unwrap().display();
        assert!(hcl_page.contains("attr tags  {}\n"), "{hcl_page}");
        assert!(hcl_page.contains("attr ports  []\n"), "{hcl_page}");
        assert!(hcl_page.contains("attr env  \"prod\"\n"), "{hcl_page}");

        // Non-config source files (Rust, JS, Python) remain completely untouched.
        let mut rs_snap = Snapshot::from_text(
            "src/lib.rs",
            "pub fn alpha(x: usize) -> usize {\n    x\n}\n".into(),
        );
        rs_snap.index("src/lib.rs").unwrap();
        let rs_page = rs_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            rs_page.contains("#1 L1-3 function alpha  pub fn alpha(x: usize) -> usize\n"),
            "{rs_page}"
        );

        let mut js_snap = Snapshot::from_text(
            "app.js",
            "export function build(x) {\n  return { x };\n}\n".into(),
        );
        js_snap.index("app.js").unwrap();
        let js_page = js_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            js_page.contains("#1 L1-3 function build  export (x)\n"),
            "{js_page}"
        );

        let mut py_snap = Snapshot::from_text(
            "app.py",
            "def build(x: int) -> dict:\n    return {}\n".into(),
        );
        py_snap.index("app.py").unwrap();
        let py_page = py_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            py_page.contains("#1 L1-2 function build  (x: int) -> dict:\n"),
            "{py_page}"
        );

        // Text-page fallback on a malformed JSON file never drops its page label.
        let mut broken_snap =
            Snapshot::from_text("broken.json", "{\n  \"unterminated\": [\n".into());
        broken_snap.index("broken.json").unwrap();
        let broken_page = broken_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            broken_page.contains("#1 L1-2 text lines-1  {\n"),
            "{broken_page}"
        );

        // JSON5 root array strips lone `{` / `[` delimiters while preserving exact spans.
        let json5 = concat!(
            "[\n",
            "  {\n",
            "    name: 'first',\n",
            "    retries: +3,\n",
            "  },\n",
            "  [\n",
            "    'a',\n",
            "    'b',\n",
            "  ],\n",
            "  {},\n",
            "]\n",
        );
        let mut json5_snap = Snapshot::from_text("items.json5", json5.into());
        json5_snap.index("items.json5").unwrap();
        let json5_rev = json5_snap.revision.clone();
        let json5_page = json5_snap.page("", None, 40, 4096).unwrap().display();
        assert!(json5_page.contains("#1 L2-5 item first\n"), "{json5_page}");
        assert!(json5_page.contains("#2 L6-9 item [1]\n"), "{json5_page}");
        assert!(
            json5_page.contains("#3 L10-10 item [2]  {},\n"),
            "{json5_page}"
        );
        assert!(!json5_page.contains("  {\n"), "{json5_page}");
        assert!(!json5_page.contains("  [\n"), "{json5_page}");
        let j5_span = json5_snap
            .resolve(&format!("{json5_rev}#1"), None, true)
            .unwrap();
        assert_eq!(
            &json5_snap.text[j5_span],
            "  {\n    name: 'first',\n    retries: +3,\n  },\n"
        );
    }

    #[test]
    fn mdx_outline_handles_frontmatter_esm_jsx_fences_and_tables_without_false_headings() {
        let mut mdx = String::from(concat!(
            "---\n",
            "title: API Guide\n",
            "sidebar_position: 2\n",
            "---\n\n",
            "import { Callout } from '@/components/Callout';\n",
            "import {\n",
            "  Tabs,\n",
            "  Tab,\n",
            "} from '@/components/Tabs';\n\n",
            "export const meta = {\n",
            "  version: '2.0',\n",
            "};\n",
            "---\n\n",
            "export const LiveDemo = () => (\n",
            "  <div>\n",
            "# Not a heading inside export\n",
            "  </div>\n",
            ");\n\n",
            "# API Guide\n\n",
            "{/*\n",
            "# Not a heading inside JSX comment\n",
            "*/}\n\n",
            "<Callout type=\"info\" meta={{ level: 1 }}>\n",
            "# Not a heading inside Callout JSX\n",
            "</Callout>\n\n",
            "<CodeBlock\n",
            "  title=\"demo\"\n",
            "  code={`\n",
            "# Not a heading inside JSX prop\n",
            "echo ok\n",
            "`}\n",
            "/>\n\n",
            "## Examples\n\n",
            "```ts\n",
            "# Not a heading inside code fence\n",
        ));
        for i in 1..=14 {
            mdx.push_str(&format!("const step{i} = {i};\n"));
        }
        mdx.push_str("```\n\n## Endpoints\n\n| Method | Path |\n| --- | --- |\n");
        for i in 1..=8 {
            mdx.push_str(&format!("| GET | /v1/item-{i} |\n"));
        }

        let mut snap = Snapshot::from_text("docs/api.mdx", mdx.clone());
        snap.index("docs/api.mdx").unwrap();
        assert!(snap.is_markdown);
        let rev = snap.revision.clone();
        let syms = snap.symbols();
        assert_eq!(
            syms.iter()
                .map(|(n, k, ..)| (k.as_str(), n.as_str()))
                .collect::<Vec<_>>(),
            [
                ("frontmatter", "keys: title, sidebar_position"),
                ("h1", "API Guide"),
                ("h2", "Examples"),
                ("code", "ts"),
                ("h2", "Endpoints"),
                ("table", "Method | Path (8 rows)"),
            ]
        );
        let page = snap.page("", None, 40, 8192).unwrap().display();
        // Slimmed signatures: no duplicated `# API Guide` or `---` signatures.
        assert!(
            page.contains("frontmatter keys: title, sidebar_position\n"),
            "{page}"
        );
        assert!(page.contains("h1 API Guide\n"), "{page}");
        assert!(page.contains("h2 Examples\n"), "{page}");
        assert!(page.contains("code ts\n"), "{page}");
        assert!(page.contains("h2 Endpoints\n"), "{page}");
        assert!(page.contains("table Method | Path (8 rows)\n"), "{page}");
        assert!(!page.contains("Not a heading"), "{page}");

        // Exact `expand` bytes include original JSX inside `# API Guide`!
        let h1_span = snap.resolve(&format!("{rev}#2"), None, true).unwrap();
        assert!(snap.text[h1_span.clone()].starts_with("# API Guide\n"));
        assert!(snap.text[h1_span].contains("<Callout type=\"info\""));
    }

    #[test]
    fn bazel_cmake_and_env_snapshot_folding_expand_and_match_safety() {
        // Bazel `load(...)` folds cleanly in both `page` and `window`.
        let build = concat!(
            "load(\"@rules_rust//rust:defs.bzl\", \"rust_library\")\n",
            "load(\"@rules_python//python:defs.bzl\", \"py_test\")\n",
            "load(\"@rules_go//go:def.bzl\", \"go_library\")\n\n",
            "rust_library(\n",
            "    name = \"core\",\n",
            "    srcs = [\"lib.rs\"],\n",
            ")\n\n",
            "py_test(\n",
            "    name = \"checkout_test\",\n",
            "    srcs = [\"checkout_test.py\"],\n",
            ")\n",
        );
        let mut bsnap = Snapshot::from_text("BUILD.bazel", build.into());
        bsnap.index("BUILD.bazel").unwrap();
        let brev = bsnap.revision.clone();
        let bpage = bsnap.page("", None, 40, 4096).unwrap().display();
        assert!(bpage.contains("#1..#3 L1-3 imports (3 items)\n"), "{bpage}");
        assert!(
            bpage.contains("#4 L5-8 target core  rust_library\n"),
            "{bpage}"
        );
        assert!(
            bpage.contains("#5 L10-13 target checkout_test  py_test\n"),
            "{bpage}"
        );
        let bwin = bsnap.window(1, 13).expect("bazel window").display(true);
        assert!(bwin.contains("#1..#3 L1-3 imports (3 items)\n"), "{bwin}");
        let core_span = bsnap.resolve(&format!("{brev}#4"), None, true).unwrap();
        assert_eq!(
            &bsnap.text[core_span],
            "rust_library(\n    name = \"core\",\n    srcs = [\"lib.rs\"],\n)\n"
        );

        // CMake `find_package`/`include` fold cleanly when 3+ contiguous imports appear.
        let cmake = concat!(
            "cmake_minimum_required(VERSION 3.22)\n",
            "project(demo)\n",
            "find_package(Threads REQUIRED)\n",
            "find_package(OpenSSL REQUIRED)\n",
            "include(GNUInstallDirs)\n",
            "add_executable(app main.cpp)\n",
        );
        let mut csnap = Snapshot::from_text("CMakeLists.txt", cmake.into());
        csnap.index("CMakeLists.txt").unwrap();
        let cpage = csnap.page("", None, 40, 4096).unwrap().display();
        assert!(cpage.contains("#3..#5 L3-5 imports (3 items)\n"), "{cpage}");
        assert!(
            cpage.contains("#6 L6-6 target app  add_executable(app main.cpp)\n"),
            "{cpage}"
        );

        // `.env`: `--match` CANNOT probe secret values, only key names and section headers.
        let secret = concat!("sk-proj-", "secretvalue123456");
        let db = concat!("postgres://user:", "pass@host/db");
        let env = format!("# Secrets\nOPENAI_API_KEY={secret}\nDATABASE_URL={db}\n");
        let mut esnap = Snapshot::from_text(".env", env);
        esnap.index(".env").unwrap();
        let epage = esnap.page("", None, 40, 4096).unwrap().display();
        assert!(!epage.contains(secret) && !epage.contains(db), "{epage}");
        assert!(epage.contains("var OPENAI_API_KEY\n"), "{epage}");
        assert!(epage.contains("var DATABASE_URL\n"), "{epage}");
        let probe = esnap
            .page("secretvalue123456", None, 40, 4096)
            .unwrap()
            .display();
        assert!(
            !probe.contains("OPENAI_API_KEY"),
            "--match must not act as a side-channel on .env values:\n{probe}"
        );
        let key_match = esnap.page("OPENAI", None, 40, 4096).unwrap().display();
        assert!(key_match.contains("var OPENAI_API_KEY\n"), "{key_match}");
    }

    #[test]
    fn sql_ddl_outlines_cover_views_routines_triggers_enums_indexes_alters_and_exact_spans() {
        let create_table = concat!(
            "CREATE TABLE IF NOT EXISTS public.orders (\n",
            "    id BIGINT PRIMARY KEY,\n",
            "    customer_email TEXT NOT NULL,\n",
            "    subtotal_cents BIGINT NOT NULL,\n",
            "    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n",
            ");",
        );
        let create_enum = "CREATE TYPE order_status AS ENUM ('draft', 'open', 'paid');";
        let alter_table = concat!(
            "ALTER TABLE public.orders\n",
            "    ADD COLUMN status order_status NOT NULL DEFAULT 'draft',\n",
            "    ADD COLUMN notes TEXT;",
        );
        let create_index = concat!(
            "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_orders_email\n",
            "    ON public.orders (customer_email)\n",
            "    WHERE status <> 'draft';",
        );
        let create_view = concat!(
            "CREATE OR REPLACE VIEW active_orders AS\n",
            "SELECT id, customer_email, subtotal_cents\n",
            "FROM public.orders\n",
            "WHERE status = 'open';",
        );
        let create_mat_view = concat!(
            "CREATE MATERIALIZED VIEW daily_revenue AS\n",
            "SELECT date_trunc('day', created_at) AS day, SUM(subtotal_cents) AS total\n",
            "FROM public.orders\n",
            "GROUP BY 1;",
        );
        let create_fn = concat!(
            "CREATE OR REPLACE FUNCTION calc_tax(amount NUMERIC, rate NUMERIC)\n",
            "RETURNS NUMERIC\n",
            "LANGUAGE plpgsql\n",
            "AS $$\n",
            "BEGIN\n",
            "    IF amount <= 0 THEN\n",
            "        RETURN 0;\n",
            "    END IF;\n",
            "    RETURN ROUND(amount * rate, 2);\n",
            "END;\n",
            "$$;",
        );
        let create_proc = concat!(
            "CREATE OR REPLACE PROCEDURE archive_orders(cutoff DATE)\n",
            "LANGUAGE plpgsql\n",
            "AS $body$\n",
            "BEGIN\n",
            "    DELETE FROM public.orders WHERE created_at < cutoff;\n",
            "END;\n",
            "$body$;",
        );
        let create_trigger = concat!(
            "CREATE TRIGGER trg_orders_audit\n",
            "AFTER INSERT OR UPDATE ON public.orders\n",
            "BEGIN\n",
            "    INSERT INTO audit_log(order_id) VALUES (NEW.id);\n",
            "    UPDATE metrics SET touched = CASE WHEN touched > 0 THEN touched + 1 ELSE 1 END;\n",
            "END;",
        );

        let sql = format!(
            "{create_table}\n\n{create_enum}\n\n{alter_table}\n\n{create_index}\n\n{create_view}\n\n{create_mat_view}\n\n{create_fn}\n\n{create_proc}\n\n{create_trigger}\n"
        );
        let mut snap = Snapshot::from_text("db/migrations/001_commerce.sql", sql);
        snap.index("db/migrations/001_commerce.sql").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 8192).unwrap().display();

        // Every DDL statement shows a concise, clean header (NO column/SELECT/body dumps).
        assert!(
            page.contains("table public.orders  CREATE TABLE IF NOT EXISTS public.orders\n"),
            "{page}"
        );
        assert!(
            !page.contains("subtotal_cents"),
            "table/view bodies must not dump into outline signatures:\n{page}"
        );
        assert!(
            page.contains(
                "enum order_status  CREATE TYPE order_status AS ENUM ('draft', 'open', 'paid')\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "alter table public.orders  ADD COLUMN status order_status NOT NULL DEFAULT 'draft'\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "index idx_orders_email  CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_orders_email ON public.orders (customer_email)\n"
            ),
            "{page}"
        );
        assert!(
            page.contains("view active_orders  CREATE OR REPLACE VIEW active_orders\n"),
            "{page}"
        );
        assert!(
            page.contains("view daily_revenue  CREATE MATERIALIZED VIEW daily_revenue\n"),
            "{page}"
        );
        assert!(
            page.contains(
                "function calc_tax  CREATE OR REPLACE FUNCTION calc_tax(amount NUMERIC, rate NUMERIC) RETURNS NUMERIC\n"
            ),
            "{page}"
        );
        assert!(!page.contains("ROUND(amount"), "{page}");
        assert!(
            page.contains(
                "procedure archive_orders  CREATE OR REPLACE PROCEDURE archive_orders(cutoff DATE)\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "trigger trg_orders_audit  CREATE TRIGGER trg_orders_audit AFTER INSERT OR UPDATE ON public.orders\n"
            ),
            "{page}"
        );

        // `expand` by symbol name `public.orders` stays unambiguous despite `ALTER TABLE public.orders`.
        let table_span = snap.resolve("public.orders", Some(&rev), true).unwrap();
        assert!(
            snap.text[table_span.clone()].starts_with("CREATE TABLE IF NOT EXISTS public.orders")
                && snap.text[table_span].contains("created_at TIMESTAMPTZ"),
            "unexpected table span"
        );

        // Exact spans for `ALTER TABLE`, `CREATE UNIQUE INDEX`, and compound `BEGIN...END;` trigger.
        for (kind, name, expected) in [
            ("alter", "table public.orders", alter_table),
            ("index", "idx_orders_email", create_index),
            ("trigger", "trg_orders_audit", create_trigger),
        ] {
            let idx = snap
                .entries
                .iter()
                .position(|e| e.kind == kind && e.name == name)
                .unwrap_or_else(|| panic!("missing {kind} {name} in:\n{page}"));
            let span = snap
                .resolve(&format!("{rev}#{}", idx + 1), None, true)
                .unwrap();
            let got = &snap.text[span];
            assert!(
                got == expected || format!("{got};") == expected,
                "{kind} {name} span mismatch:\ngot: {got:?}\nexp: {expected:?}"
            );
        }

        // `--kind` filtering isolates specific SQL DDL kinds cleanly.
        let idx_and_alter = snap
            .page_filtered("", "index|alter", None, 40, 4096)
            .unwrap()
            .display();
        assert!(
            idx_and_alter.contains("index idx_orders_email"),
            "{idx_and_alter}"
        );
        assert!(
            idx_and_alter.contains("alter table public.orders"),
            "{idx_and_alter}"
        );
        assert!(
            !idx_and_alter.contains("view active_orders"),
            "{idx_and_alter}"
        );
    }

    #[test]
    fn outline_pagination_after_kind_filter_and_actionable_stale_errors() {
        let mut src = String::from(concat!(
            "use std::fmt;\n",
            "use std::fs;\n",
            "use std::io;\n",
            "use std::path::Path;\n\n",
            "pub struct Alpha { pub a: u8 }\n",
            "pub struct Beta { pub b: u8 }\n",
            "pub fn run_alpha() {}\n",
            "pub fn run_beta() {}\n",
            "pub fn run_gamma() {}\n",
        ));
        let mut snap = Snapshot::from_text("src/app.rs", src.clone());
        snap.index("src/app.rs").unwrap();
        let rev = snap.revision.clone();

        // 1. Folded cursor `--after REV#1..#4` resumes cleanly after the 4 folded imports.
        let after_fold = snap
            .page_filtered("", "", Some(&format!("{rev}#1..#4")), 40, 4096)
            .unwrap();
        assert_eq!(after_fold.entries[0].id, 5);
        assert_eq!(after_fold.entries[0].name, "Alpha");

        // 2. `--kind` supports `|` and `,`, case-insensitively, and reports exact remaining matches.
        let p1 = snap.page_filtered("", "FUNCTION", None, 1, 4096).unwrap();
        assert_eq!(p1.entries.len(), 1);
        assert_eq!(p1.entries[0].name, "run_alpha");
        assert_eq!(p1.progress.as_deref(), Some("… 2 more matching entries\n"));
        let next1 = p1.next.as_deref().expect("page 1 next");
        let p2 = snap
            .page_filtered("", "function", Some(next1), 1, 4096)
            .unwrap();
        assert_eq!(p2.entries[0].name, "run_beta");
        assert_eq!(p2.progress.as_deref(), Some("… 1 more matching entry\n"));
        let p3 = snap
            .page_filtered("", "function", p2.next.as_deref(), 1, 4096)
            .unwrap();
        assert_eq!(p3.entries[0].name, "run_gamma");
        assert!(p3.next.is_none());
        assert!(p3.progress.is_none());

        // Combining `--kind` + `--match` intersects both filters.
        let combo = snap
            .page_filtered("beta", "struct,function", None, 40, 4096)
            .unwrap();
        let combo_names: Vec<_> = combo.entries.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(combo_names, ["Beta", "run_beta"]);

        // Cursor pointing at the last entry returns empty page with no `next`.
        let at_end = snap
            .page_filtered(
                "",
                "",
                Some(&format!("{rev}#{}", snap.entries.len())),
                40,
                4096,
            )
            .unwrap();
        assert!(at_end.entries.is_empty());
        assert!(at_end.next.is_none());

        // 3. Stale revision and bad cursor errors give actionable guidance and never dump file text.
        let stale_rev_err = snap
            .resolve("000000000000000000000000#5", None, true)
            .unwrap_err()
            .to_string();
        assert!(stale_rev_err.contains("stale revision"), "{stale_rev_err}");
        assert!(stale_rev_err.contains(&rev), "{stale_rev_err}");
        assert!(
            stale_rev_err.contains("justless read src/app.rs --outline"),
            "{stale_rev_err}"
        );
        assert!(
            !stale_rev_err.contains("pub struct Alpha"),
            "{stale_rev_err}"
        );

        let stale_cursor_err = snap
            .page_filtered("", "", Some("000000000000000000000000#1"), 40, 4096)
            .err()
            .expect("stale cursor error")
            .to_string();
        assert!(
            stale_cursor_err.contains("stale page cursor"),
            "{stale_cursor_err}"
        );
        assert!(stale_cursor_err.contains(&rev), "{stale_cursor_err}");
        assert!(
            stale_cursor_err.contains("justless read src/app.rs --outline"),
            "{stale_cursor_err}"
        );

        let oob_cursor_err = snap
            .page_filtered("", "", Some(&format!("{rev}#999")), 40, 4096)
            .err()
            .expect("oob cursor error")
            .to_string();
        assert!(oob_cursor_err.contains("outside 1..="), "{oob_cursor_err}");

        let bad_cursor_err = snap
            .page_filtered("", "", Some("not-a-cursor"), 40, 4096)
            .err()
            .expect("bad cursor error")
            .to_string();
        assert!(
            bad_cursor_err.contains("invalid page cursor"),
            "{bad_cursor_err}"
        );

        // 4. Tiny budget (128 B) stays strictly within budget even on a 1,100-entry file.
        src.clear();
        for i in 0..1100 {
            src.push_str(&format!("pub fn fn_{i:04}() {{}}\n"));
        }
        let mut big = Snapshot::from_text("src/big.rs", src);
        big.index("src/big.rs").unwrap();
        let tiny = big
            .page_filtered("", "", Some(&format!("{}#1050", big.revision)), 40, 128)
            .unwrap()
            .display();
        assert!(tiny.len() <= 128, "len={}:\n{tiny}", tiny.len());
        assert!(tiny.contains("next --after "), "{tiny}");
    }

    #[test]
    fn snapshot_asyncapi_compose_and_terraform_exact_spans_and_zero_secret_leakage() {
        // 1. AsyncAPI 2.6 YAML end-to-end Snapshot expand + `--match` safety.
        let amqp_pw = concat!("SnapAmqp", "Secret11");
        let async_v2 = format!(
            concat!(
                "asyncapi: 2.6.0\n",
                "servers:\n",
                "  prod:\n",
                "    url: {amqp_scheme}://svc:{amqp_pw}@mq.internal:5672\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      summary: Publish order created\n",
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
            ),
            amqp_scheme = "amqp",
            amqp_pw = amqp_pw,
        );
        let mut a2 = Snapshot::from_text("spec/asyncapi.yaml", async_v2);
        a2.index("spec/asyncapi.yaml").unwrap();
        let a2_rev = a2.revision.clone();
        let a2_page = a2.page("", None, 40, 4096).unwrap().display();
        assert!(
            a2_page.contains("channel orders.created [publish]\n"),
            "{a2_page}"
        );
        assert!(
            a2_page.contains("operation publish orders.created  summary: Publish order created\n"),
            "{a2_page}"
        );
        assert!(a2_page.contains("message OrderCreated\n"), "{a2_page}");
        assert!(a2_page.contains("schema OrderPayload\n"), "{a2_page}");
        assert!(!a2_page.contains(amqp_pw), "{a2_page}");
        let op_idx = a2
            .entries
            .iter()
            .position(|e| e.kind == "operation" && e.name == "publish orders.created")
            .unwrap();
        let op_span = a2
            .resolve(&format!("{a2_rev}#{}", op_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &a2.text[op_span],
            concat!(
                "    publish:\n",
                "      summary: Publish order created\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
            )
        );

        // 2. AsyncAPI 3.0 JSON end-to-end Snapshot expand.
        let async_v3 = r##"{
  "asyncapi": "3.0.0",
  "channels": {
    "orders.created": {
      "address": "orders.created"
    }
  },
  "operations": {
    "publishOrderCreated": {
      "action": "send",
      "channel": { "$ref": "#/channels/orders.created" },
      "summary": "Send order event"
    }
  },
  "components": {
    "messages": {
      "OrderCreated": {
        "payload": { "$ref": "#/components/schemas/OrderPayload" }
      }
    },
    "schemas": {
      "OrderPayload": {
        "type": "object"
      }
    }
  }
}
"##;
        let mut a3 = Snapshot::from_text("spec/asyncapi.json", async_v3.into());
        a3.index("spec/asyncapi.json").unwrap();
        let a3_rev = a3.revision.clone();
        let a3_page = a3.page("", None, 40, 4096).unwrap().display();
        assert!(a3_page.contains("channel orders.created\n"), "{a3_page}");
        assert!(
            a3_page.contains(
                "operation send orders.created (publishOrderCreated)  \"summary\": \"Send order event\"\n"
            ),
            "{a3_page}"
        );
        assert!(a3_page.contains("message OrderCreated\n"), "{a3_page}");
        assert!(a3_page.contains("schema OrderPayload\n"), "{a3_page}");
        let msg_idx = a3
            .entries
            .iter()
            .position(|e| e.kind == "message" && e.name == "OrderCreated")
            .unwrap();
        let msg_span = a3
            .resolve(&format!("{a3_rev}#{}", msg_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &a3.text[msg_span],
            "      \"OrderCreated\": {\n        \"payload\": { \"$ref\": \"#/components/schemas/OrderPayload\" }\n      }\n"
        );

        // 3. Docker Compose YAML end-to-end Snapshot expand + `--match` safety.
        let env_pw = concat!("ComposeEnv", "Secret22");
        let cmd_pw = concat!("ComposeCmd", "Secret33");
        let compose = format!(
            concat!(
                "services:\n",
                "  api:\n",
                "    image: ghcr.io/acme/api:1.0\n",
                "    ports:\n",
                "      - \"8080:8080\"\n",
                "    depends_on:\n",
                "      - db\n",
                "    environment:\n",
                "      DB_PASSWORD: {env_pw}\n",
                "    command: curl {https_scheme}://u:{cmd_pw}@internal/ping\n",
                "  db:\n",
                "    image: postgres:16\n",
                "secrets:\n",
                "  api_key:\n",
                "    file: ./secret_file_path.txt\n",
            ),
            https_scheme = "https",
            env_pw = env_pw,
            cmd_pw = cmd_pw,
        );
        let mut cs = Snapshot::from_text("docker-compose.yml", compose);
        cs.index("docker-compose.yml").unwrap();
        let cs_rev = cs.revision.clone();
        let cs_page = cs.page("", None, 40, 4096).unwrap().display();
        assert!(
            cs_page.contains(
                "service service.api [image=ghcr.io/acme/api:1.0, ports=8080:8080, depends_on=db]\n"
            ),
            "{cs_page}"
        );
        assert!(cs_page.contains("section secrets [api_key]\n"), "{cs_page}");
        for forbidden in [env_pw, cmd_pw, "secret_file_path.txt"] {
            assert!(!cs_page.contains(forbidden), "{cs_page}");
            let probe = cs.page(forbidden, None, 40, 4096).unwrap().display();
            assert!(
                !probe.contains("service.") && !probe.contains("secrets"),
                "{probe}"
            );
        }
        let db_idx = cs
            .entries
            .iter()
            .position(|e| e.name.starts_with("service.db"))
            .unwrap();
        let db_span = cs
            .resolve(&format!("{cs_rev}#{}", db_idx + 1), None, true)
            .unwrap();
        assert_eq!(&cs.text[db_span], "  db:\n    image: postgres:16\n");

        // 4. Terraform `.tf` and `.tfvars` end-to-end Snapshot expand + zero secret leakage.
        let tf_pw = concat!("TfVarPass", "Secret44");
        let tf_tok = concat!("TfLocalTok", "Secret55");
        let tf = format!(
            concat!(
                "terraform {{\n",
                "  required_version = \">= 1.6\"\n",
                "}}\n\n",
                "provider \"aws\" {{\n",
                "  region = var.region\n",
                "}}\n\n",
                "variable \"db_password\" {{\n",
                "  type      = string\n",
                "  default   = \"{tf_pw}\"\n",
                "  sensitive = true\n",
                "}}\n\n",
                "locals {{\n",
                "  env       = \"prod\"\n",
                "  api_token = \"{tf_tok}\"\n",
                "}}\n\n",
                "data \"aws_caller_identity\" \"current\" {{}}\n\n",
                "module \"vpc\" {{\n",
                "  source = \"./modules/vpc\"\n",
                "}}\n\n",
                "resource \"aws_s3_bucket\" \"logs\" {{\n",
                "  bucket = \"acme-${{local.env}}\"\n",
                "}}\n\n",
                "output \"bucket_arn\" {{\n",
                "  value = aws_s3_bucket.logs.arn\n",
                "}}\n",
            ),
            tf_pw = tf_pw,
            tf_tok = tf_tok,
        );
        let mut tfs = Snapshot::from_text("infra/main.tf", tf);
        tfs.index("infra/main.tf").unwrap();
        let tf_rev = tfs.revision.clone();
        let tf_page = tfs.page("", None, 40, 4096).unwrap().display();
        for expected in [
            "terraform terraform",
            "provider provider.aws",
            "variable var.db_password",
            "local local.env",
            "local local.api_token",
            "data data.aws_caller_identity.current",
            "module module.vpc",
            "resource aws_s3_bucket.logs",
            "output output.bucket_arn",
        ] {
            assert!(
                tf_page.contains(expected),
                "missing {expected} in:\n{tf_page}"
            );
        }
        for forbidden in [tf_pw, tf_tok] {
            assert!(!tf_page.contains(forbidden), "{tf_page}");
            let probe = tfs.page(forbidden, None, 40, 4096).unwrap().display();
            assert!(
                !probe.contains("var.db_password") && !probe.contains("local.api_token"),
                "{probe}"
            );
        }
        let res_span = tfs
            .resolve("aws_s3_bucket.logs", Some(&tf_rev), true)
            .unwrap();
        assert!(
            tfs.text[res_span.clone()].starts_with("resource \"aws_s3_bucket\" \"logs\" {")
                && tfs.text[res_span].contains("bucket = \"acme-${local.env}\""),
            "unexpected resource span"
        );

        // `.tfvars`: keys-only + `--match` cannot probe values + 1-var fallback hides value.
        let tfvars_secret = concat!("TfvarsVal", "Secret66");
        let tfvars = format!("region = \"us-west-2\"\ndb_password = \"{tfvars_secret}\"\n");
        let mut vs = Snapshot::from_text("prod.auto.tfvars", tfvars);
        vs.index("prod.auto.tfvars").unwrap();
        let v_rev = vs.revision.clone();
        let v_page = vs.page("", None, 40, 4096).unwrap().display();
        assert!(v_page.contains("var region\n"), "{v_page}");
        assert!(v_page.contains("var db_password\n"), "{v_page}");
        assert!(
            !v_page.contains("us-west-2") && !v_page.contains(tfvars_secret),
            "{v_page}"
        );
        let v_probe = vs.page(tfvars_secret, None, 40, 4096).unwrap().display();
        assert!(
            !v_probe.contains("db_password"),
            "--match leaked tfvars:\n{v_probe}"
        );
        let pw_span = vs.resolve(&format!("{v_rev}#2"), None, true).unwrap();
        assert_eq!(
            &vs.text[pw_span],
            format!("db_password = \"{tfvars_secret}\"\n")
        );

        let mut single_vs =
            Snapshot::from_text("only.tfvars", format!("api_key = \"{tfvars_secret}\"\n"));
        single_vs.index("only.tfvars").unwrap();
        let single_page = single_vs.page("", None, 40, 4096).unwrap().display();
        assert!(!single_page.contains(tfvars_secret), "{single_page}");
        assert!(single_page.contains("lines-1\n"), "{single_page}");
    }
}
