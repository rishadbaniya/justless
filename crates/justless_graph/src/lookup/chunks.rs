//! Splits a file into the places lookup ranks: one per symbol, Markdown
//! section, configuration block or text window.

use std::borrow::Cow;
use std::path::Path;

use justless_syntax::config_outline;
use justless_syntax::idl_graph::{self, IdlLanguage};
use justless_syntax::polyglot::{Grammar, Parsers};
use justless_syntax::rust_syntax;

/// Field order inside a posting: name, signature, doc comments, body, path.
pub const NAME: usize = 0;
pub const SIG: usize = 1;
pub const DOC: usize = 2;
pub const BODY: usize = 3;
pub const PATH: usize = 4;
pub const FIELDS: usize = 5;

const MAX_NAME: usize = 100;
const MAX_CHUNKS: usize = 2_000;
const FILE_CHUNK_LINES: usize = 80;
const TEXT_WINDOW: usize = 60;
const DOC_BLOCK: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Code,
    Doc,
    Text,
    Data,
    Log,
}

impl Class {
    pub fn bits(self) -> u8 {
        match self {
            Self::Code => 0,
            Self::Doc => 1,
            Self::Text => 2,
            Self::Data => 3,
            Self::Log => 4,
        }
    }

    pub fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Code,
            1 => Self::Doc,
            2 => Self::Text,
            3 => Self::Data,
            4 => Self::Log,
            _ => return None,
        })
    }

    /// The `source` value lookup reports for results of this class.
    pub fn source(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Doc => "doc",
            Self::Text => "text",
            Self::Data => "data",
            Self::Log => "log",
        }
    }

    /// How strongly results of this class compete: data files and logs rank low.
    pub fn prior(self) -> f64 {
        match self {
            Self::Code | Self::Doc => 1.0,
            Self::Text => 0.8,
            Self::Data => 0.2,
            Self::Log => 0.5,
        }
    }
}

/// One ranked place. Lines are 1-based and `start..=end` is the displayed range.
pub struct Chunk<'a> {
    pub start: usize,
    pub end: usize,
    pub declaration: usize,
    pub name: String,
    pub kind: String,
    pub test: bool,
    pub class: Class,
    /// Text of the name, signature, doc and body fields. The path field is
    /// shared by every chunk of a file and added when the chunk is indexed.
    pub fields: [Vec<Cow<'a, str>>; 4],
}

impl<'a> Chunk<'a> {
    fn new(start: usize, end: usize, name: &str, kind: &str, class: Class) -> Self {
        Self {
            start,
            end,
            declaration: start,
            name: clip(name, MAX_NAME),
            kind: kind.to_owned(),
            test: false,
            class,
            fields: Default::default(),
        }
    }

    fn add(&mut self, field: usize, text: impl Into<Cow<'a, str>>) {
        self.fields[field].push(text.into());
    }
}

/// Clips `text` to at most `limit` bytes on a character boundary, marking the cut.
pub fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(limit.saturating_sub('…'.len_utf8()));
    format!("{}…", &text[..end])
}

const DATA_EXTENSIONS: &[&str] = &["csv", "tsv", "jsonl", "ndjson", "lock", "svg", "map", "log"];
const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Gemfile.lock",
    "go.sum",
    "composer.lock",
];

fn file_name(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn file_stem(file: &str) -> &str {
    let name = file_name(file);
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name)
}

fn extension(file: &str) -> String {
    Path::new(file_name(file))
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn ends_with_ignore_ascii_case(text: &str, suffix: &[u8]) -> bool {
    text.len() >= suffix.len()
        && text.as_bytes()[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn grammar_for(file: &str, text: &str) -> Option<Grammar> {
    Grammar::detect(file, text).or_else(|| {
        (extension(file) == "hh" && Grammar::Cpp.is_available()).then_some(Grammar::Cpp)
    })
}

fn is_bazel_build_file(file: &str) -> bool {
    matches!(
        file_name(file).to_ascii_lowercase().as_str(),
        "build" | "build.bazel" | "buck"
    )
}

fn is_build_file(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    let ext = extension(file);
    matches!(
        lower.as_str(),
        "build"
            | "build.bazel"
            | "workspace"
            | "workspace.bazel"
            | "module.bazel"
            | "buck"
            | "cmakelists.txt"
    ) || matches!(ext.as_str(), "bzl" | "cmake")
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_number(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= byte_offset)
        .max(1)
}

/// How a file is chunked and how its results rank.
pub fn classify(file: &str, text: &str, lines: usize) -> Class {
    let name = file_name(file);
    let extension = extension(file);
    let is_idl = IdlLanguage::detect(file, text).is_some();
    if DATA_EXTENSIONS.contains(&extension.as_str())
        || ends_with_ignore_ascii_case(name, b".min.js")
        || ends_with_ignore_ascii_case(name, b"-lock.json")
        || LOCKFILES.contains(&name)
        || text.len() > 300 * lines.max(1)
        || (!is_idl && extension == "json" && lines > 400)
    {
        Class::Data
    } else if matches!(extension.as_str(), "md" | "markdown" | "mdx") {
        Class::Doc
    } else if extension == "rs"
        || grammar_for(file, text).is_some()
        || is_idl
        || is_build_file(file)
    {
        Class::Code
    } else {
        Class::Text
    }
}

/// Whether a path names test code.
pub fn test_path(file: &str) -> bool {
    let (dir, name) = file.rsplit_once('/').map_or(("", file), |(d, n)| (d, n));
    (!dir.is_empty()
        && dir
            .split('/')
            .any(|part| matches!(part, "test" | "tests" | "__tests__" | "spec" | "e2e")))
        || file.contains("_test.")
        || file.contains(".test.")
        || file.contains(".spec.")
        || name.starts_with("test_")
        || file.ends_with("_tests.rs")
}

/// A comment line: `//`, `#` (not `#[`), `/*`, `*`, `--`, `;` or a triple quote.
pub fn is_comment(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("//")
        || (line.starts_with('#') && !line[1..].starts_with('['))
        || line.starts_with("/*")
        || line.starts_with('*')
        || line.starts_with("--")
        || line.starts_with(';')
        || line.starts_with("\"\"\"")
        || line.starts_with("'''")
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// The chunks of one file, in line order. `parsers` is reused across files.
pub fn chunk<'a>(file: &str, text: &'a str, parsers: &mut Parsers) -> Vec<Chunk<'a>> {
    let lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return Vec::new();
    }
    let chunks = match classify(file, text, lines.len()) {
        Class::Data => return data(file, &lines),
        Class::Doc => markdown(file, &lines),
        // Code without definitions is split like text but keeps its class.
        Class::Code => match code(file, text, &lines, parsers) {
            Some(Some(chunks)) => chunks,
            Some(None) => return data(file, &lines),
            None => plain(file, &lines, Class::Code),
        },
        Class::Text | Class::Log => plain(file, &lines, Class::Text),
    };
    if chunks.len() > MAX_CHUNKS {
        data(file, &lines)
    } else {
        chunks
    }
}

/// The chunks of a file split like plain text, for a file whose parser failed.
pub fn plain_text<'a>(file: &str, text: &'a str) -> Vec<Chunk<'a>> {
    let lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return Vec::new();
    }
    let class = match classify(file, text, lines.len()) {
        Class::Log => Class::Text,
        class => class,
    };
    plain(file, &lines, class)
}

fn data<'a>(file: &str, lines: &[&'a str]) -> Vec<Chunk<'a>> {
    let name = file_name(file);
    let mut chunk = Chunk::new(1, lines.len(), name, "data", Class::Data);
    chunk.add(NAME, name.to_owned());
    let first = lines[0];
    chunk.add(SIG, &first[..first.floor_char_boundary(400)]);
    vec![chunk]
}

struct Definition {
    start: usize,
    end: usize,
    declaration: usize,
    /// The simple name followed by the qualified path segments.
    terms: String,
    /// Optional contextual terms added to the DOC field (such as AsyncAPI
    /// section kind and enclosing/target channel addresses).
    doc_terms: Option<String>,
    display: String,
    kind: String,
    test: bool,
}

fn push_term_token(buf: &mut String, token: &str) {
    if token.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push(' ');
    }
    buf.push_str(token);
}

fn definitions(file: &str, text: &str, lines: usize, parsers: &mut Parsers) -> Vec<Definition> {
    let mut definitions = Vec::new();
    if extension(file) == "rs" {
        let parsed = rust_syntax::parse(text);
        if let Ok(syntax) = &parsed {
            for symbol in &syntax.symbols {
                let display = symbol.path.join("::");
                definitions.push(Definition {
                    start: symbol.start,
                    end: symbol.end,
                    declaration: symbol.declaration,
                    terms: format!("{} {}", symbol.name, display),
                    doc_terms: None,
                    display,
                    kind: symbol.kind.clone(),
                    test: symbol.test,
                });
            }
        }
        drop(parsed);
        // proc-macro2 keeps every parsed file's text in a thread-local source map.
        // Nothing parsed above outlives this point (the syntax facts hold plain line
        // numbers and a parse error has been dropped), so clearing it is safe.
        proc_macro2::extra::invalidate_current_thread_spans();
    } else if let Some(grammar) = grammar_for(file, text)
        && let Ok(facts) = parsers.parse(grammar, text)
    {
        for definition in facts.definitions {
            definitions.push(Definition {
                start: definition.start,
                end: definition.end,
                declaration: definition.declaration,
                terms: format!("{} {}", definition.name, definition.path),
                doc_terms: None,
                display: definition.path,
                kind: definition.kind,
                test: definition.test,
            });
        }
    } else if let Some(idl_lang) = IdlLanguage::detect(file, text) {
        let facts = idl_graph::parse(idl_lang, text);
        let def_count = facts.definitions.len();
        let mut extra_terms: Vec<String> = vec![String::new(); def_count];
        for route in &facts.routes {
            if let Some(slot) = extra_terms.get_mut(route.handler) {
                if let Some(m) = route.method {
                    push_term_token(slot, m.as_str());
                }
                push_term_token(slot, &route.path);
            }
        }
        let mut channel_addrs: Vec<Vec<&str>> = vec![Vec::new(); def_count];
        for (def_idx, addr) in &facts.channel_addresses {
            if let Some(slot) = extra_terms.get_mut(*def_idx) {
                push_term_token(slot, addr);
            }
            if let Some(addrs) = channel_addrs.get_mut(*def_idx)
                && !addrs.contains(&addr.as_str())
            {
                addrs.push(addr.as_str());
            }
        }
        let mut extra_docs: Vec<String> = vec![String::new(); def_count];
        if idl_lang == IdlLanguage::AsyncApi {
            for (idx, def) in facts.definitions.iter().enumerate() {
                extra_docs[idx] = format!("asyncapi {}", def.kind);
            }
            for reference in &facts.references {
                if let (Some(from_idx), Some(to_idx)) = (reference.from, reference.target)
                    && let (Some(from_def), Some(to_def)) = (
                        facts.definitions.get(from_idx),
                        facts.definitions.get(to_idx),
                    )
                    && from_def.kind == "operation"
                    && to_def.kind == "channel"
                {
                    let slot = &mut extra_docs[from_idx];
                    push_term_token(slot, &to_def.name);
                    for addr in &channel_addrs[to_idx] {
                        push_term_token(slot, addr);
                    }
                }
            }
        }
        for (idx, definition) in facts.definitions.into_iter().enumerate() {
            let mut terms = format!("{} {}", definition.name, definition.path);
            if let Some(extra) = extra_terms.get(idx)
                && !extra.is_empty()
            {
                terms.push(' ');
                terms.push_str(extra);
            }
            let doc_terms = extra_docs.get(idx).filter(|doc| !doc.is_empty()).cloned();
            definitions.push(Definition {
                start: definition.start,
                end: definition.end,
                declaration: definition.declaration,
                terms,
                doc_terms,
                display: definition.path,
                kind: definition.kind,
                test: definition.test,
            });
        }
    } else if is_build_file(file) {
        let line_starts = compute_line_starts(text);
        let sections = config_outline::sections(file, text, &line_starts);
        let bazel_pkg =
            is_bazel_build_file(file).then(|| file.rsplit_once('/').map_or("", |(dir, _)| dir));
        for section in sections {
            let start = line_number(&line_starts, section.bytes.start);
            let end_byte = section.bytes.end.saturating_sub(1).max(section.bytes.start);
            let end = line_number(&line_starts, end_byte);
            let declaration = line_number(&line_starts, section.signature_start);
            let mut terms = section.name.clone();
            if section.kind == "target"
                && let Some(pkg) = bazel_pkg
            {
                let label = format!("//{pkg}:{}", section.name);
                push_term_token(&mut terms, &label);
            }
            definitions.push(Definition {
                start,
                end,
                declaration,
                terms,
                doc_terms: None,
                display: section.name,
                kind: section.kind.to_owned(),
                test: section.kind == "test",
            });
        }
    }
    definitions.retain(|definition| definition.kind != "file");
    for definition in &mut definitions {
        definition.end = definition.end.clamp(1, lines);
        definition.start = definition.start.clamp(1, definition.end);
        definition.declaration = definition
            .declaration
            .clamp(definition.start, definition.end);
    }
    definitions.sort_by_key(|definition| (definition.start, std::cmp::Reverse(definition.end)));
    definitions
}

/// Line numbers in `start..=end` outside every range in `nested`, which must be
/// sorted by start.
fn own_lines(start: usize, end: usize, nested: &[(usize, usize)]) -> Vec<usize> {
    let mut own = Vec::new();
    let mut line = start;
    for &(from, to) in nested {
        while line < from && line <= end {
            own.push(line);
            line += 1;
        }
        line = line.max(to + 1);
    }
    while line <= end {
        own.push(line);
        line += 1;
    }
    own
}

/// Ranges in `ranges` (sorted by start, then end descending) strictly inside
/// the range at `index`.
fn nested(ranges: &[(usize, usize)], index: usize) -> Vec<(usize, usize)> {
    let (start, end) = ranges[index];
    let mut inside = ranges
        .iter()
        .enumerate()
        .filter(|&(other, &(from, to))| {
            other != index && start <= from && to <= end && (from, to) != (start, end)
        })
        .map(|(_, &range)| range)
        .collect::<Vec<_>>();
    inside.sort_unstable();
    inside
}

fn starts_docstring(line: &str) -> bool {
    let line = line.trim_start();
    let line = line
        .strip_prefix(['r', 'u', 'R', 'U', 'b', 'f'])
        .unwrap_or(line);
    line.starts_with("\"\"\"") || line.starts_with("'''")
}

/// Symbol chunks, `None` when the file has no definitions, or `Some(None)`
/// when it has too many to be worth splitting.
fn code<'a>(
    file: &str,
    text: &str,
    lines: &[&'a str],
    parsers: &mut Parsers,
) -> Option<Option<Vec<Chunk<'a>>>> {
    let definitions = definitions(file, text, lines.len(), parsers);
    if definitions.is_empty() {
        return None;
    }
    if definitions.len() > MAX_CHUNKS {
        return Some(None);
    }
    let line = |number: usize| lines[number - 1];
    let test_file = test_path(file);
    // A comment or decorator block directly above a definition is part of it,
    // but never reaches back into an earlier definition that already ended.
    let mut ranges = Vec::with_capacity(definitions.len());
    let mut open = Vec::<usize>::new();
    let mut closed = 0;
    for (index, definition) in definitions.iter().enumerate() {
        while let Some(&top) = open.last() {
            if definitions[top].end < definition.start {
                closed = closed.max(definitions[top].end);
                open.pop();
            } else {
                break;
            }
        }
        let mut first = definition.start;
        while first > 1
            && first - 1 > closed
            && definition.start - first < DOC_BLOCK
            && (is_comment(line(first - 1)) || line(first - 1).trim_start().starts_with('@'))
        {
            first -= 1;
        }
        ranges.push((first, definition.end));
        open.push(index);
    }
    let mut chunks = Vec::new();
    for (index, definition) in definitions.iter().enumerate() {
        let (first, end) = ranges[index];
        let own = own_lines(first, end, &nested(&ranges, index));
        let mut chunk = Chunk::new(
            first,
            end,
            &definition.display,
            &definition.kind,
            Class::Code,
        );
        chunk.declaration = definition.declaration;
        chunk.test = definition.test || test_file;
        chunk.add(NAME, definition.terms.clone());
        if let Some(doc_terms) = &definition.doc_terms {
            chunk.add(DOC, doc_terms.clone());
        }
        let mut used = vec![false; own.len()];
        let position = |number: usize| own.binary_search(&number).ok();
        // Doc: the block above, and comments or decorators between the start and the name
        // (the index starts a decorated Python definition at its first decorator).
        for (slot, &number) in own.iter().enumerate() {
            if number < definition.start
                || (number < definition.declaration
                    && (is_comment(line(number)) || line(number).trim_start().starts_with('@')))
            {
                chunk.add(DOC, line(number));
                used[slot] = true;
            }
        }
        // Signature: from the name to the line that opens the body.
        let mut last_signature = definition.declaration;
        for number in definition.declaration..=end.min(definition.declaration + 3) {
            let Some(slot) = position(number) else {
                continue;
            };
            chunk.add(SIG, line(number));
            used[slot] = true;
            last_signature = number;
            if line(number).trim_end().ends_with(['{', ':', ';', ')']) {
                break;
            }
        }
        // A leading docstring belongs with the doc comments.
        if let Some(slot) = own.iter().position(|&number| number > last_signature)
            && starts_docstring(line(own[slot]))
        {
            let opening = line(own[slot]).trim();
            let quote = if opening.contains("'''") {
                "'''"
            } else {
                "\"\"\""
            };
            let closes_here = opening
                .find(quote)
                .is_some_and(|at| opening[at + 3..].contains(quote));
            for (offset, &number) in own[slot..].iter().take(DOC_BLOCK).enumerate() {
                chunk.add(DOC, line(number));
                used[slot + offset] = true;
                if closes_here || (offset > 0 && line(number).contains(quote)) {
                    break;
                }
            }
        }
        for (slot, &number) in own.iter().enumerate() {
            if !used[slot] {
                chunk.add(BODY, line(number));
            }
        }
        chunks.push(chunk);
    }
    // Lines outside every definition, such as imports and module comments.
    let mut covered = vec![false; lines.len() + 1];
    for &(first, end) in &ranges {
        covered[first..=end].fill(true);
    }
    let mut runs = Vec::<Vec<usize>>::new();
    let uncovered = covered
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, covered)| !**covered)
        .map(|(number, _)| number);
    for number in uncovered {
        match runs.last_mut() {
            Some(run) if number - run[run.len() - 1] <= 3 && number - run[0] < FILE_CHUNK_LINES => {
                run.push(number)
            }
            _ => runs.push(vec![number]),
        }
    }
    let stem = file_stem(file);
    for run in &runs {
        let first = run.iter().position(|&number| !is_blank(line(number)));
        let last = run.iter().rposition(|&number| !is_blank(line(number)));
        let (Some(first), Some(last)) = (first, last) else {
            continue;
        };
        let run = &run[first..=last];
        if run
            .iter()
            .filter(|&&number| !is_blank(line(number)))
            .count()
            < 2
        {
            continue;
        }
        let mut chunk = Chunk::new(run[0], run[run.len() - 1], stem, "file", Class::Code);
        chunk.test = test_file;
        chunk.declaration = run[0];
        chunk.add(NAME, stem.to_owned());
        for &number in run {
            let field = if is_comment(line(number)) { DOC } else { BODY };
            chunk.add(field, line(number));
        }
        chunks.push(chunk);
    }
    chunks.sort_by_key(|chunk| (chunk.start, std::cmp::Reverse(chunk.end)));
    Some(Some(chunks))
}

/// One chunk per heading, as `read` outlines Markdown, running to the next
/// heading of any level. Lines before the first heading form a preamble.
fn markdown<'a>(file: &str, lines: &[&'a str]) -> Vec<Chunk<'a>> {
    let headings = justless_core::markdown::headings(lines);
    let name = file_name(file);
    let stem = file_stem(file);
    let mut chunks = Vec::new();
    let preamble = headings
        .first()
        .map_or(lines.len(), |heading| heading.first);
    if lines[..preamble]
        .iter()
        .filter(|line| !is_blank(line))
        .count()
        >= 2
    {
        let mut chunk = Chunk::new(1, preamble, name, "section", Class::Doc);
        chunk.add(NAME, name.to_owned());
        chunk.add(DOC, stem.to_owned());
        for line in &lines[..preamble] {
            chunk.add(BODY, *line);
        }
        chunks.push(chunk);
    }
    let mut ancestors = Vec::<(usize, &str)>::new();
    for (index, heading) in headings.iter().enumerate() {
        // `end` is the 1-based last line of the chunk and the 0-based line after it.
        let end = headings
            .get(index + 1)
            .map_or(lines.len(), |next| next.first);
        while ancestors
            .last()
            .is_some_and(|(depth, _)| *depth >= heading.level)
        {
            ancestors.pop();
        }
        let title = heading.title.as_str();
        let display = if title.is_empty() { name } else { title };
        let mut chunk = Chunk::new(heading.first + 1, end, display, "section", Class::Doc);
        chunk.add(NAME, title.to_owned());
        for (_, ancestor) in &ancestors {
            chunk.add(DOC, ancestor.to_string());
        }
        chunk.add(DOC, stem.to_owned());
        for line in &lines[heading.last + 1..end] {
            chunk.add(BODY, *line);
        }
        chunks.push(chunk);
        ancestors.push((heading.level, title));
    }
    chunks
}

/// The name of a `[section]` header line, such as TOML or INI tables.
fn section(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('[')?.strip_suffix(']')?;
    (!inner.is_empty() && !inner.contains(']')).then(|| inner.trim())
}

/// The key of a `key = value` or `"key": value` line.
fn key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix('"').unwrap_or(line);
    let length = line
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        .count();
    if length == 0 {
        return None;
    }
    let rest = &line[length..];
    let rest = rest.strip_prefix('"').unwrap_or(rest).trim_start();
    rest.starts_with([':', '=']).then(|| &line[..length])
}

/// Configuration and other text: split at `[section]` headers, then into windows.
fn plain<'a>(file: &str, lines: &[&'a str], class: Class) -> Vec<Chunk<'a>> {
    let name = file_name(file);
    let mut segments = Vec::<(usize, usize, &str)>::new();
    let mut current = (1, name);
    for (index, line) in lines.iter().enumerate() {
        let number = index + 1;
        if let Some(title) = section(line) {
            if number > current.0 {
                segments.push((current.0, number - 1, current.1));
            }
            current = (number, title);
        }
    }
    segments.push((current.0, lines.len(), current.1));
    let mut chunks = Vec::new();
    for (start, end, title) in segments {
        let mut first = start;
        while first <= end {
            let last = (first + TEXT_WINDOW - 1).min(end);
            let window = &lines[first - 1..last];
            if window.iter().any(|line| !is_blank(line)) {
                let mut chunk = Chunk::new(first, last, title, "text", class);
                chunk.declaration = first
                    + window
                        .iter()
                        .position(|line| !is_blank(line))
                        .unwrap_or_default();
                chunk.add(NAME, format!("{title} {name}"));
                for line in window {
                    if let Some(key) = key(line) {
                        chunk.add(SIG, key);
                    }
                    chunk.add(BODY, *line);
                }
                chunks.push(chunk);
            }
            first = last + 1;
        }
    }
    chunks
}

/// Line numbers of a chunk whose text was indexed, given the ranges of the
/// other chunks in its file. Used to pick snippet lines without parsing again.
pub fn indexed_lines(
    class: Class,
    range: (usize, usize),
    others: impl Iterator<Item = (usize, usize)>,
) -> Vec<usize> {
    if class == Class::Data {
        return vec![range.0];
    }
    let mut inside = others
        .filter(|&(from, to)| range.0 <= from && to <= range.1 && (from, to) != range)
        .collect::<Vec<_>>();
    inside.sort_unstable();
    own_lines(range.0, range.1, &inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(chunks: &[Chunk]) -> Vec<String> {
        chunks
            .iter()
            .map(|chunk| {
                format!(
                    "{}-{} {} {}{}",
                    chunk.start,
                    chunk.end,
                    chunk.kind,
                    chunk.name,
                    if chunk.test { " test" } else { "" }
                )
            })
            .collect()
    }

    fn field(chunk: &Chunk, field: usize) -> Vec<String> {
        chunk.fields[field]
            .iter()
            .map(|text| text.trim().to_owned())
            .collect()
    }

    #[test]
    fn rust_children_are_excluded_from_their_parent() {
        let source = "\
//! Retry policy.
use std::time::Duration;

/// How long to wait.
#[derive(Debug)]
pub struct Policy {
    attempts: u32,
}

/// Shared behaviour.
pub trait Backoff {
    /// Delay before an attempt.
    fn delay(&self, attempt: u32) -> Duration;

    /// Whether to give up.
    fn give_up(&self) -> bool {
        false
    }
}
";
        let chunks = chunk("src/policy.rs", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-2 file policy",
                "4-8 struct Policy",
                "10-19 trait Backoff",
                "12-13 method Backoff::delay",
                "15-18 method Backoff::give_up"
            ]
        );
        let policy = &chunks[1];
        assert_eq!(field(policy, DOC), ["/// How long to wait."]);
        assert_eq!(field(policy, SIG), ["pub struct Policy {"]);
        assert_eq!(
            field(policy, BODY),
            ["#[derive(Debug)]", "attempts: u32,", "}"]
        );
        let backoff = &chunks[2];
        assert_eq!(field(backoff, DOC), ["/// Shared behaviour."]);
        assert_eq!(field(backoff, SIG), ["pub trait Backoff {"]);
        assert_eq!(field(backoff, BODY), ["", "}"]);
        assert_eq!(field(&chunks[3], DOC), ["/// Delay before an attempt."]);
        assert_eq!(field(&chunks[0], DOC), ["//! Retry policy."]);
        assert_eq!(
            indexed_lines(
                Class::Code,
                (10, 19),
                [(12, 13), (15, 18), (4, 8)].into_iter()
            ),
            [10, 11, 14, 19]
        );
    }

    #[test]
    fn python_decorators_and_docstrings() {
        let source = "\
import time


@retry(times=3)
def download(url, tries=3):
    \"\"\"Download a file,
    retrying on failure.\"\"\"
    return fetch(url)


def test_download():
    assert download('x')
";
        let chunks = chunk("scripts/fetch.py", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            ["4-8 function download", "11-12 function test_download test"]
        );
        let download = &chunks[0];
        assert_eq!(download.declaration, 5);
        assert_eq!(
            field(download, DOC),
            [
                "@retry(times=3)",
                "\"\"\"Download a file,",
                "retrying on failure.\"\"\""
            ]
        );
        assert_eq!(field(download, SIG), ["def download(url, tries=3):"]);
        assert_eq!(field(download, BODY), ["return fetch(url)"]);
    }

    #[test]
    fn markdown_sections_follow_source_headings() {
        let source = "\
Intro line one.
Intro line two.
# Operations
```sh
# not a heading
```
## Deploy
Ship it.
### Rollback
Undo it.
## Retries
Downloads are retried.
";
        let chunks = chunk("docs/operations.md", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-2 section operations.md",
                "3-6 section Operations",
                "7-8 section Deploy",
                "9-10 section Rollback",
                "11-12 section Retries"
            ]
        );
        assert_eq!(
            field(&chunks[3], DOC),
            ["Operations", "Deploy", "operations"]
        );
        assert_eq!(field(&chunks[4], DOC), ["Operations", "operations"]);
        assert_eq!(field(&chunks[1], BODY), ["```sh", "# not a heading", "```"]);
    }

    #[test]
    fn markdown_sections_start_at_setext_headings() {
        let source = "\
# Install

Run the installer.

Usage
=====

Call the tool.

<div>
# not a heading
</div>

Flags across
two lines
---------
Pass --help.
";
        let chunks = chunk("README.md", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-4 section Install",
                "5-13 section Usage",
                "14-17 section Flags across two lines"
            ]
        );
        assert_eq!(field(&chunks[1], BODY)[..2], ["", "Call the tool."]);
        assert_eq!(field(&chunks[2], DOC), ["Usage", "README"]);
        assert_eq!(field(&chunks[2], BODY), ["Pass --help."]);
    }

    #[test]
    fn configuration_sections_and_keys() {
        let source = "\
name = \"app\"

[server]
port = 8080

[retry]
max_attempts = 5
\"base_delay_ms\": 250
";
        let chunks = chunk("config/app.toml", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            ["1-2 text app.toml", "3-5 text server", "6-8 text retry"]
        );
        assert_eq!(field(&chunks[2], SIG), ["max_attempts", "base_delay_ms"]);
        assert_eq!(field(&chunks[0], SIG), ["name"]);
        let long = (1..=130)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let chunks = chunk("notes.txt", &long, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-60 text notes.txt",
                "61-120 text notes.txt",
                "121-130 text notes.txt"
            ]
        );
    }

    #[test]
    fn data_files_index_only_their_first_line() {
        let lock = "{\n  \"retry\": 1\n}\n";
        let chunks = chunk("package-lock.json", lock, &mut Parsers::default());
        assert_eq!(summary(&chunks), ["1-3 data package-lock.json"]);
        assert!(chunks[0].fields[BODY].is_empty());
        assert_eq!(field(&chunks[0], SIG), ["{"]);
        let wide = format!("{}\n", "x".repeat(301));
        assert_eq!(classify("notes.txt", &wide, 1), Class::Data);
        assert_eq!(classify("notes.txt", &"x".repeat(300), 1), Class::Text);
        assert_eq!(classify("data/events.csv", "a,b\n", 1), Class::Data);
        assert_eq!(classify("web/app.min.js", "a\n", 1), Class::Data);
        assert_eq!(classify("go.sum", "a\n", 1), Class::Data);
        assert_eq!(classify("docs/guide.mdx", "a\n", 1), Class::Doc);
        assert_eq!(classify("web/client.ts", "a\n", 1), Class::Code);
        let many = (0..2_001)
            .map(|n| format!("[s{n}]\nk = 1\n"))
            .collect::<String>();
        let chunks = chunk("big.ini", &many, &mut Parsers::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].class, Class::Data);
    }

    #[test]
    fn test_paths_and_comments() {
        for path in [
            "tests/cli.rs",
            "src/__tests__/a.ts",
            "a/spec/b.rb",
            "web/a.test.ts",
            "web/a.spec.js",
            "pkg/a_test.go",
            "test_fetch.py",
            "py/test_fetch.py",
            "src/lookup_tests.rs",
        ] {
            assert!(test_path(path), "{path}");
        }
        for path in ["src/contest.rs", "latest/a.rs", "src/testing.rs"] {
            assert!(!test_path(path), "{path}");
        }
        for line in [
            "// a", "  # a", "#", "/* a", " * a", "-- a", "; a", "\"\"\"a", "'''",
        ] {
            assert!(is_comment(line), "{line}");
        }
        for line in ["#[derive(Debug)]", "let a = 1;", "@decorator", ""] {
            assert!(!is_comment(line), "{line}");
        }
        assert_eq!(clip(&"é".repeat(60), 100).len(), 99);
        assert!(clip(&"é".repeat(60), 100).ends_with('…'));
    }

    #[test]
    fn unparsable_code_falls_back_to_text() {
        let chunks = chunk(
            "src/broken.rs",
            "fn broken( {\n  let x\n",
            &mut Parsers::default(),
        );
        assert_eq!(summary(&chunks), ["1-2 text broken.rs"]);
        assert_eq!(chunks[0].class, Class::Code);
        let generated = (0..2_001)
            .map(|n| format!("fn f{n}() {{}}\n"))
            .collect::<String>();
        let chunks = chunk("src/generated.rs", &generated, &mut Parsers::default());
        assert_eq!(summary(&chunks), ["1-2001 data generated.rs"]);
    }

    #[test]
    fn idl_schemas_classify_as_code_and_chunk_by_indexed_definitions() {
        let proto = "\
syntax = \"proto3\";
package acme.orders.v1;

// Creates a customer order.
service OrderService {
  // Submit a new order.
  rpc CreateOrder(CreateOrderRequest) returns (Order);
}

message Order {
  message LineItem {
    string sku = 1;
  }
  string id = 1;
  OrderStatus status = 2;
}

enum OrderStatus {
  ORDER_STATUS_PENDING = 0;
}
";
        assert_eq!(
            classify("proto/orders.proto", proto, proto.lines().count()),
            Class::Code
        );
        let proto_chunks = chunk("proto/orders.proto", proto, &mut Parsers::default());
        assert!(proto_chunks.iter().all(|c| c.class == Class::Code));
        assert_eq!(
            summary(&proto_chunks),
            [
                "1-2 file orders",
                "4-8 service OrderService",
                "6-7 rpc OrderService::CreateOrder",
                "10-16 message Order",
                "11-13 message Order::LineItem",
                "18-20 enum OrderStatus",
            ]
        );
        assert_eq!(field(&proto_chunks[2], DOC), ["// Submit a new order."]);

        let graphql = "\
scalar DateTime
interface Node {
  id: ID!
}
enum OrderStatus {
  PENDING
  PAID
}
type Order implements Node {
  id: ID!
  status: OrderStatus!
}
input OrderFilter {
  status: OrderStatus
}
union SearchResult = Order
type Query {
  orders(filter: OrderFilter): [Order!]!
}
type Mutation {
  createOrder(id: ID!): Order!
}
type Subscription {
  orderUpdated(id: ID!): Order!
}
";
        for path in ["schema/orders.graphql", "schema/orders.gql"] {
            assert_eq!(
                classify(path, graphql, graphql.lines().count()),
                Class::Code
            );
            let gql_chunks = chunk(path, graphql, &mut Parsers::default());
            assert!(gql_chunks.iter().all(|c| c.class == Class::Code));
            let kinds_names: Vec<(&str, &str)> = gql_chunks
                .iter()
                .map(|c| (c.kind.as_str(), c.name.as_str()))
                .collect();
            for expected in [
                ("scalar", "DateTime"),
                ("interface", "Node"),
                ("enum", "OrderStatus"),
                ("type", "Order"),
                ("input", "OrderFilter"),
                ("union", "SearchResult"),
                ("query", "Query::orders"),
                ("mutation", "Mutation::createOrder"),
                ("subscription", "Subscription::orderUpdated"),
            ] {
                assert!(
                    kinds_names.contains(&expected),
                    "{path}: missing {expected:?} in {kinds_names:?}"
                );
            }
        }

        let prisma = "\
datasource db {
  provider = \"postgresql\"
}

/// Customer purchase order.
model Order {
  id     Int         @id
  status OrderStatus
}

view ActiveOrder {
  id Int
}

enum OrderStatus {
  PENDING
  PAID
}

type Address {
  city String
}
";
        assert_eq!(
            classify("prisma/schema.prisma", prisma, prisma.lines().count()),
            Class::Code
        );
        let prisma_chunks = chunk("prisma/schema.prisma", prisma, &mut Parsers::default());
        assert!(prisma_chunks.iter().all(|c| c.class == Class::Code));
        let prisma_kinds: Vec<(&str, &str)> = prisma_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str()))
            .collect();
        for expected in [
            ("model", "Order"),
            ("view", "ActiveOrder"),
            ("enum", "OrderStatus"),
            ("type", "Address"),
        ] {
            assert!(
                prisma_kinds.contains(&expected),
                "missing {expected:?} in {prisma_kinds:?}"
            );
        }
    }

    #[test]
    fn openapi_specs_classify_as_code_and_normal_yaml_json_do_not() {
        let openapi_yaml = "\
openapi: 3.0.3
servers:
  - url: /api/v1
paths:
  /orders/{id}:
    # Fetch one order.
    get:
      operationId: getOrder
      responses:
        '200':
          description: ok
components:
  schemas:
    Order:
      type: object
      properties:
        id:
          type: string
";
        assert_eq!(
            classify(
                "api/openapi.yaml",
                openapi_yaml,
                openapi_yaml.lines().count()
            ),
            Class::Code
        );
        let oa_chunks = chunk("api/openapi.yaml", openapi_yaml, &mut Parsers::default());
        assert!(oa_chunks.iter().all(|c| c.class == Class::Code));
        let oa_kinds: Vec<(&str, &str, usize, usize)> = oa_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str(), c.start, c.end))
            .collect();
        assert!(
            oa_kinds.contains(&("endpoint", "getOrder", 6, 11)),
            "expected getOrder chunk with leading comment: {oa_kinds:?}"
        );
        assert!(
            oa_kinds.contains(&("schema", "Order", 14, 18)),
            "expected Order schema chunk: {oa_kinds:?}"
        );
        let ep_chunk = oa_chunks.iter().find(|c| c.name == "getOrder").unwrap();
        assert!(
            field(ep_chunk, NAME)
                .iter()
                .any(|t| t.contains("/api/v1/orders/:param")),
            "endpoint NAME terms should include normalized route path: {:?}",
            field(ep_chunk, NAME)
        );

        // Large Swagger 2.0 JSON (>400 lines) still classifies as Class::Code (not Data).
        let mut large_swagger = String::from(
            "{\n  \"swagger\": \"2.0\",\n  \"basePath\": \"/v2\",\n  \"paths\": {\n    \"/items\": {\n      \"get\": {\n        \"operationId\": \"listItems\"\n      }\n    }\n  },\n  \"definitions\": {\n",
        );
        for i in 0..140 {
            if i > 0 {
                large_swagger.push_str(",\n");
            }
            large_swagger.push_str(&format!(
                "    \"Model{i}\": {{\n      \"type\": \"object\",\n      \"description\": \"m{i}\"\n    }}"
            ));
        }
        large_swagger.push_str("\n  }\n}\n");
        let line_count = large_swagger.lines().count();
        assert!(line_count > 400);
        assert_eq!(
            classify("api/swagger.json", &large_swagger, line_count),
            Class::Code
        );
        let sw_chunks = chunk("api/swagger.json", &large_swagger, &mut Parsers::default());
        assert!(
            sw_chunks
                .iter()
                .any(|c| c.kind == "endpoint" && c.name == "listItems")
        );

        // Ordinary JSON/YAML config files MUST NOT classify as Class::Code.
        let pkg = "{\"name\": \"app\", \"dependencies\": {\"openapi\": \"3.0.0\"}}\n";
        let tsconfig = "{\"compilerOptions\": {\"paths\": {\"@/*\": [\"src/*\"]}}}\n";
        let ci = "name: CI\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        let compose = "version: '3.8'\nservices:\n  api:\n    image: node:20\n";
        let k8s = "apiVersion: v1\nkind: Service\nmetadata:\n  name: api\n";
        for (file, text) in [
            ("package.json", pkg),
            ("tsconfig.json", tsconfig),
            (".github/workflows/ci.yml", ci),
            ("docker-compose.yml", compose),
            ("k8s/service.yaml", k8s),
        ] {
            assert_eq!(
                classify(file, text, text.lines().count()),
                Class::Text,
                "{file} must stay Class::Text"
            );
        }
    }

    #[test]
    fn asyncapi_specs_classify_as_code_and_index_channel_addresses_while_normal_configs_stay_text()
    {
        let asyncapi_yaml = "\
asyncapi: 2.6.0
info:
  title: Order Events
  version: 1.0.0
channels:
  # Emitted when an order is created.
  orders.created:
    publish:
      operationId: publishOrderCreated
      message:
        $ref: '#/components/messages/OrderCreated'
  billing/{tenant}/invoices:
    subscribe:
      operationId: onBillingInvoice
      message:
        $ref: '#/components/messages/InvoiceEvent'
components:
  messages:
    OrderCreated:
      payload:
        $ref: '#/components/schemas/OrderCreatedPayload'
    InvoiceEvent:
      payload:
        $ref: '#/components/schemas/InvoicePayload'
  schemas:
    OrderCreatedPayload:
      type: object
      properties:
        orderId:
          type: string
    InvoicePayload:
      type: object
";
        assert_eq!(
            classify(
                "events/orders.yaml",
                asyncapi_yaml,
                asyncapi_yaml.lines().count()
            ),
            Class::Code
        );
        let yaml_chunks = chunk("events/orders.yaml", asyncapi_yaml, &mut Parsers::default());
        assert!(yaml_chunks.iter().all(|c| c.class == Class::Code));
        let yaml_kinds: Vec<(&str, &str)> = yaml_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str()))
            .collect();
        for expected in [
            ("channel", "orders.created"),
            ("channel", "billing/{tenant}/invoices"),
            ("operation", "publishOrderCreated"),
            ("operation", "onBillingInvoice"),
            ("message", "OrderCreated"),
            ("schema", "OrderCreatedPayload"),
        ] {
            assert!(
                yaml_kinds.contains(&expected),
                "missing {expected:?} in {yaml_kinds:?}"
            );
        }
        let ch_orders = yaml_chunks
            .iter()
            .find(|c| c.kind == "channel" && c.name == "orders.created")
            .unwrap();
        assert!(
            field(ch_orders, DOC)
                .iter()
                .any(|d| d.contains("asyncapi channel")),
            "channel DOC should carry asyncapi channel context: {:?}",
            field(ch_orders, DOC)
        );
        let op_pub = yaml_chunks
            .iter()
            .find(|c| c.kind == "operation" && c.name == "publishOrderCreated")
            .unwrap();
        assert!(
            field(op_pub, DOC)
                .iter()
                .any(|d| d.contains("orders.created")),
            "operation DOC should carry enclosing channel name: {:?}",
            field(op_pub, DOC)
        );

        // AsyncAPI 3.0 JSON (including >400-line specs) classifies as Class::Code
        // and appends `channel_addresses` into searchable NAME terms.
        let mut asyncapi_json = String::from(
            r##"{
  "asyncapi": "3.0.0",
  "info": { "title": "Order Events", "version": "1.0.0" },
  "channels": {
    "orderCreated": {
      "address": "orders.created",
      "messages": {
        "orderCreatedMsg": { "$ref": "#/components/messages/OrderCreated" }
      }
    }
  },
  "operations": {
    "consumeOrderCreated": {
      "action": "receive",
      "channel": { "$ref": "#/channels/orderCreated" },
      "messages": [
        { "$ref": "#/channels/orderCreated/messages/orderCreatedMsg" }
      ]
    }
  },
  "components": {
    "messages": {
      "OrderCreated": {
        "payload": { "$ref": "#/components/schemas/OrderCreatedPayload" }
      }
    },
    "schemas": {
      "OrderCreatedPayload": {
        "type": "object",
        "properties": { "id": { "type": "string" } }
      }"##,
        );
        for i in 0..140 {
            asyncapi_json.push_str(&format!(
                ",\n      \"ExtraModel{i}\": {{\n        \"type\": \"object\",\n        \"description\": \"m{i}\"\n      }}"
            ));
        }
        asyncapi_json.push_str("\n    }\n  }\n}\n");
        let line_count = asyncapi_json.lines().count();
        assert!(line_count > 400);
        assert_eq!(
            classify("events/asyncapi.json", &asyncapi_json, line_count),
            Class::Code
        );
        let json_chunks = chunk(
            "events/asyncapi.json",
            &asyncapi_json,
            &mut Parsers::default(),
        );
        assert!(json_chunks.iter().all(|c| c.class == Class::Code));
        let ch_json = json_chunks
            .iter()
            .find(|c| c.kind == "channel" && c.name == "orderCreated")
            .unwrap();
        assert!(
            field(ch_json, NAME)
                .iter()
                .any(|t| t.contains("orders.created")),
            "AsyncAPI 3.0 channel NAME terms must include channel address alias: {:?}",
            field(ch_json, NAME)
        );
        let op_json = json_chunks
            .iter()
            .find(|c| c.kind == "operation" && c.name == "consumeOrderCreated")
            .unwrap();
        assert!(
            field(op_json, DOC)
                .iter()
                .any(|t| t.contains("orders.created")),
            "AsyncAPI 3.0 operation DOC terms must include target channel address: {:?}",
            field(op_json, DOC)
        );

        // Ordinary YAML/JSON/JSON5 files with asyncapi mentions never promote to Class::Code.
        for (file, text) in [
            (
                "package.json",
                "{\"name\": \"demo\", \"dependencies\": {\"asyncapi\": \"3.0.0\"}}\n",
            ),
            (
                "config/app.json5",
                "{\n  // asyncapi: 3.0.0\n  broker: 'kafka',\n}\n",
            ),
            (
                "docker-compose.yml",
                "version: '3.8'\nservices:\n  broker:\n    image: asyncapi/cli\n",
            ),
            (
                "k8s/deploy.yaml",
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: broker\n",
            ),
        ] {
            assert_eq!(
                classify(file, text, text.lines().count()),
                Class::Text,
                "{file} must stay Class::Text"
            );
        }
    }

    #[test]
    fn polyglot_zig_elixir_cpp_and_build_files_classify_and_chunk_cleanly() {
        let mut parsers = Parsers::default();

        // Build files (Bazel Starlark & CMake) classify as Class::Code and chunk structurally.
        let bazel = "\
load(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_test\")

rust_library(
    name = \"pkg_lib\",
    srcs = [\"src/lib.rs\"],
)

rust_test(
    name = \"unit_test\",
    deps = [\":pkg_lib\"],
)
";
        assert_eq!(
            classify("pkg/BUILD.bazel", bazel, bazel.lines().count()),
            Class::Code
        );
        let bazel_chunks = chunk("pkg/BUILD.bazel", bazel, &mut parsers);
        assert!(bazel_chunks.iter().all(|c| c.class == Class::Code));
        let unit_chunk = bazel_chunks
            .iter()
            .find(|c| c.kind == "target" && c.name == "unit_test")
            .unwrap();
        assert!(
            field(unit_chunk, NAME)
                .iter()
                .any(|t| t.contains("//pkg:unit_test")),
            "Bazel target NAME terms should include //pkg:unit_test label: {:?}",
            field(unit_chunk, NAME)
        );

        let bzl = "\
def order_rule(name):
    native.rust_library(name = name)

def billing_rule(name):
    native.rust_test(name = name)
";
        assert_eq!(
            classify("defs/rules.bzl", bzl, bzl.lines().count()),
            Class::Code
        );
        let bzl_chunks = chunk("defs/rules.bzl", bzl, &mut parsers);
        assert!(bzl_chunks.iter().any(|c| c.name == "order_rule"));

        let cmake = "\
cmake_minimum_required(VERSION 3.22)
project(OrderEngine)
add_library(order_core STATIC src/order.cpp)
add_test(NAME order_unit_test COMMAND order_core_test)
";
        for path in ["CMakeLists.txt", "cmake/OrderHelpers.cmake"] {
            assert_eq!(classify(path, cmake, cmake.lines().count()), Class::Code);
            let cm_chunks = chunk(path, cmake, &mut parsers);
            assert!(cm_chunks.iter().all(|c| c.class == Class::Code));
            assert!(cm_chunks.iter().any(|c| c.name == "order_core"));
            assert!(
                cm_chunks
                    .iter()
                    .any(|c| c.name == "order_unit_test" && c.test)
            );
        }

        // `.mdx` is Doc and `.json5` is Text.
        assert_eq!(
            classify("docs/guide.mdx", "# Guide\nHello.\n", 2),
            Class::Doc
        );
        assert_eq!(
            classify("config/app.json5", "{\n  retries: 3,\n}\n", 3),
            Class::Text
        );

        // C/C++ including `.hh` and `.hxx` headers.
        if Grammar::Cpp.is_available() {
            let cpp_hdr = "\
namespace billing {
class OrderService {
public:
    int create_order(int id);
};
}
";
            for path in [
                "include/order_service.hpp",
                "include/order_service.hh",
                "include/order_service.hxx",
                "src/order_service.cc",
                "src/order_service.cpp",
                "src/order_service.cxx",
            ] {
                assert_eq!(
                    classify(path, cpp_hdr, cpp_hdr.lines().count()),
                    Class::Code,
                    "{path}"
                );
                let chunks = chunk(path, cpp_hdr, &mut parsers);
                assert!(
                    chunks.iter().any(|c| c.name.contains("OrderService")),
                    "{path}: {:?}",
                    summary(&chunks)
                );
            }
        }
        if Grammar::C.is_available() {
            let c_src = "int create_c_order(int id) { return id; }\n";
            for path in ["src/orders.c", "include/orders.h"] {
                assert_eq!(classify(path, c_src, 1), Class::Code, "{path}");
            }
        }

        // Zig symbol chunking.
        if Grammar::Zig.is_available() {
            let zig = "\
const OrderService = struct {
    pub fn create(id: u32) u32 {
        return id;
    }
};

test \"creates zig order\" {
    _ = OrderService.create(1);
}
";
            assert_eq!(
                classify("src/orders.zig", zig, zig.lines().count()),
                Class::Code
            );
            let zig_chunks = chunk("src/orders.zig", zig, &mut parsers);
            assert!(zig_chunks.iter().all(|c| c.class == Class::Code));
            assert!(zig_chunks.iter().any(|c| c.name == "OrderService"));
            assert!(zig_chunks.iter().any(|c| c.name == "OrderService::create"));
            assert!(zig_chunks.iter().any(|c| c.test));
        }

        // Elixir `.ex` & `.exs` symbol chunking.
        if Grammar::Elixir.is_available() {
            let ex = "\
defmodule MyApp.Orders do
  def create_order(attrs) do
    attrs
  end
end
";
            for path in ["lib/my_app/orders.ex", "test/my_app/orders_test.exs"] {
                assert_eq!(
                    classify(path, ex, ex.lines().count()),
                    Class::Code,
                    "{path}"
                );
                let ex_chunks = chunk(path, ex, &mut parsers);
                assert!(ex_chunks.iter().all(|c| c.class == Class::Code));
                assert!(ex_chunks.iter().any(|c| c.name == "MyApp.Orders"));
                assert!(
                    ex_chunks
                        .iter()
                        .any(|c| c.name == "MyApp.Orders::create_order")
                );
            }
        }
    }
}
