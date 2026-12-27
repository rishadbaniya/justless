use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, ensure};

use crate::context::{
    Report, SourceCache, edge_relationship, format_line_spans_with_base, format_location_with_base,
    format_same_file_spans, hoistable_dir_prefix, is_trait_dispatch_edge, rust_trait_methods,
};
use crate::index::{Definition, Edge, Fingerprint, Index, is_call, nul_paths};
use justless_core::workspace::{Location, Workspace, display_path};
use justless_reports::summary::short;
use justless_state::history;
use justless_state::seen::Memory;
use justless_syntax::idl_graph::IdlLanguage;
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::Kind;

fn is_stopword(lower: &str) -> bool {
    lower.len() < 2
        || matches!(
            lower,
            "the"
                | "what"
                | "which"
                | "when"
                | "where"
                | "why"
                | "how"
                | "does"
                | "from"
                | "with"
                | "that"
                | "this"
                | "will"
                | "would"
                | "can"
                | "and"
                | "for"
                | "into"
                | "rename"
                | "breaks"
                | "change"
                | "changed"
                | "fix"
                | "are"
                | "our"
                | "was"
                | "did"
                | "after"
                | "before"
                | "understand"
                | "please"
                | "test"
                | "tests"
                | "failing"
                | "failed"
                | "failure"
                | "is"
                | "it"
                | "in"
                | "on"
                | "of"
                | "to"
                | "by"
                | "be"
                | "do"
                | "an"
                | "as"
                | "at"
                | "or"
                | "if"
                | "we"
                | "my"
                | "me"
                | "has"
                | "have"
                | "been"
                | "there"
                | "they"
                | "its"
                | "who"
                | "should"
                | "could"
        )
}

fn task_terms(text: &str) -> (BTreeSet<String>, HashSet<String>) {
    let mut result = BTreeSet::new();
    let mut explicit = HashSet::new();
    let mut part = String::new();
    for word in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let lower = word.to_lowercase();
        if is_stopword(&lower) {
            continue;
        }
        explicit.insert(lower.clone());
        result.insert(lower);
        part.clear();
        let mut prev_lower = false;
        for letter in word.chars() {
            if letter == '_' || (letter.is_uppercase() && prev_lower) {
                if part.len() > 1 {
                    result.insert(part.to_lowercase());
                }
                part.clear();
            }
            if letter != '_' {
                part.push(letter);
            }
            prev_lower = letter.is_lowercase();
        }
        if part.len() > 1 {
            result.insert(part.to_lowercase());
        }
    }
    (result, explicit)
}

fn terms(text: &str) -> BTreeSet<String> {
    task_terms(text).0
}

/// A light stem so that `updated`, `updates` and `update` meet, as do
/// `applied` and `apply`, `discovery` and `discover`, and `redaction`,
/// `redactor` and `redact`.
fn stem(word: &str) -> String {
    let long = |base: &&str| base.len() >= 3;
    let base = word
        .strip_suffix("ation")
        .filter(|base| base.len() >= 4)
        .or_else(|| {
            word.strip_suffix("ion")
                .filter(|base| base.len() >= 4 && base.ends_with(['t', 's']))
        })
        .or_else(|| {
            word.strip_suffix("or")
                .filter(|base| base.len() >= 4 && base.ends_with('t'))
        })
        .or_else(|| {
            word.strip_suffix('y')
                .filter(|base| base.len() >= 5 && base.ends_with("er"))
        })
        .or_else(|| word.strip_suffix("ing").filter(long))
        .or_else(|| word.strip_suffix("ed").filter(long))
        .or_else(|| {
            word.strip_suffix("es")
                .filter(|base| long(base) && base.ends_with(['s', 'x', 'h']))
        })
        .or_else(|| {
            word.strip_suffix('s')
                .filter(|base| long(base) && !base.ends_with('s'))
        })
        .unwrap_or(word);
    let base = base.strip_suffix('e').filter(long).unwrap_or(base);
    match base.strip_suffix('y') {
        Some(root) if root.len() >= 3 => format!("{root}i"),
        _ => base.to_owned(),
    }
}

/// Words the task spells like code: snake_case, camelCase, a mixed-case
/// capitalized word after the first, or a task that is a single name.
/// All-uppercase tokens (`CLI`, `API`, `SIGINT`) are returned separately so they
/// exact-match only all-uppercase symbols (`const SIGINT`), never lowercase
/// functions such as `fn cli()`.
fn identifiers(task: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let tokens: Vec<&str> = task
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| !token.is_empty())
        .collect();
    let single = tokens.len() == 1;
    let mut code = BTreeSet::new();
    let mut all_caps = BTreeSet::new();
    for (at, token) in tokens.iter().enumerate() {
        let has_upper = token.chars().any(char::is_uppercase);
        let has_lower = token.chars().any(char::is_lowercase);
        if single || token.contains('_') {
            code.insert(token.to_lowercase());
        } else if has_upper && has_lower {
            if token.chars().skip(1).any(char::is_uppercase)
                || (at > 0 && token.starts_with(char::is_uppercase))
            {
                code.insert(token.to_lowercase());
            }
        } else if has_upper && !has_lower && token.len() >= 2 {
            all_caps.insert((*token).to_owned());
        }
    }
    (code, all_caps)
}

fn changed_files(workspace: &Workspace) -> BTreeSet<String> {
    if !workspace.root.join(".git").exists() {
        return BTreeSet::new();
    }
    workspace
        .git(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            nul_paths(&o.stdout)
                .filter_map(|record| record.get(3..).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Up to three lines of `file` from `from`. In a session, lines printed
/// exactly the same way before become one line that says so, when that is at
/// most half their size.
#[allow(clippy::too_many_arguments)]
fn excerpt(
    workspace: &Workspace,
    index: &Index,
    cache: &mut SourceCache,
    shown_files: &mut BTreeSet<String>,
    file: &str,
    from: usize,
    to: usize,
    report: &mut Report,
    memory: Option<&mut Memory>,
) {
    shown_files.insert(file.to_owned());
    if crate::lookup::chunks::is_secret_file(file) {
        return;
    }
    let Some(source) = cache.get_or_try_read(workspace, file) else {
        return;
    };
    let all_lines: Vec<&str> = source.text.lines().collect();
    let masked = crate::lookup::chunks::secret_content_lines(file, &all_lines);
    let first = from.max(1);
    let max_end = to.max(first).min(first.saturating_add(2));
    let mut lines: Vec<String> = Vec::with_capacity(3);
    for line_no in first..=max_end {
        // The excerpt stops before a line the redactor, PEM scanner, or K8s
        // Secret guard would hide.
        let Some(line) = source
            .line(line_no)
            .filter(|_| masked.get(line_no - 1) != Some(&true))
        else {
            break;
        };
        lines.push(format!("    {line_no} | {}", short(line.trim(), 150)));
    }
    let Some(memory) = memory else {
        for line in &lines {
            report.line(line);
        }
        return;
    };
    let revision = source.revision(file).to_owned();
    let last = first + lines.len().saturating_sub(1);
    let note = if lines.len() > 1 {
        format!("    {first}-{last} | unchanged since you read them")
    } else {
        format!("    {first} | unchanged since you read it")
    };
    // A short declaration says more than the note, so it stays.
    let bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
    if !lines.is_empty()
        && 2 * (note.len() + 1) <= bytes
        && memory.saw_excerpt(file, &revision, &lines)
    {
        let room = report.left();
        report.line(note);
        memory.count_saved(bytes.min(room), room.saturating_sub(report.left()));
        return;
    }
    let clipped = report.clipped;
    for line in &lines {
        report.line(line);
    }
    if !clipped && !lines.is_empty() {
        memory.showed(
            file,
            &revision,
            &crate::context::seen_names(index, file, first, last),
        );
    }
    if !report.clipped && !lines.is_empty() {
        memory.remember_excerpt(file, &revision, &lines);
    }
}

/// A word without its inflection, for matching text: `hooks` to `hook`,
/// `notes` to `note`, `updated` to `updat`, `entries` to `entry`. Unlike
/// `stem`, it keeps a final `e` and `y`, so `notes` does not become `not`.
/// The flag says whether `ed` or `ing` came off, which may have taken a final
/// `e` with it, as in `updated`.
fn base(word: &str) -> (String, bool) {
    let long = |base: &&str| base.len() >= 3;
    if let Some(root) = word
        .strip_suffix("ies")
        .or_else(|| word.strip_suffix("ied"))
        .filter(long)
    {
        return (format!("{root}y"), false);
    }
    if let Some(root) = word
        .strip_suffix("ion")
        .filter(|base| base.len() >= 4 && base.ends_with(['t', 's']))
        .or_else(|| {
            word.strip_suffix("or")
                .filter(|base| base.len() >= 4 && base.ends_with('t'))
        })
        .or_else(|| {
            word.strip_suffix('y')
                .filter(|base| base.len() >= 5 && base.ends_with("er"))
        })
    {
        return (root.to_owned(), false);
    }
    if let Some(root) = word
        .strip_suffix("ing")
        .filter(long)
        .or_else(|| word.strip_suffix("ed").filter(long))
    {
        return (root.to_owned(), true);
    }
    let root = word
        .strip_suffix("es")
        .filter(|base| long(base) && base.ends_with(['s', 'x', 'h']))
        .or_else(|| {
            word.strip_suffix('s')
                .filter(|base| long(base) && !base.ends_with('s'))
        })
        .unwrap_or(word);
    (root.to_owned(), false)
}

/// Whether `token`, in lower case, is an inflection of `base`: the base itself
/// or the base with `s`, `ed`, `ing`, `er` or `ers`, or `es` after s, x, h or
/// z, allowing for a final `e` or `y` that the suffix replaces and a doubled
/// final consonant. A base that lost `ed` or `ing` (`elided`) may take back an
/// `e`. So `hook` meets `hooks` and `hooked`, `note` meets `noted` and
/// `noting`, `updated` meets `update`, and `run` meets `running`, but `note`
/// does not meet `not` or `nothing`, and `stats` does not meet `state`.
fn inflects(token: &str, base: &str, elided: bool) -> bool {
    const SUFFIXES: [&str; 6] = ["", "s", "ed", "ing", "er", "ers"];
    let Some(last) = base.chars().next_back() else {
        return false;
    };
    let cut = &base[..base.len() - last.len_utf8()];
    let rest = |prefix: &str| token.strip_prefix(prefix);
    rest(base).is_some_and(|rest| {
        SUFFIXES.contains(&rest)
            || (rest == "es" && ("sxhz".contains(last) || elided))
            || (rest == "e" && elided)
            || (last == 'e' && ["d", "r", "rs"].contains(&rest))
            || ("ts".contains(last) && ["ion", "ions", "or", "ors"].contains(&rest))
            || (base.ends_with("er") && rest == "y")
            || (!"aeiouy".contains(last)
                && rest.strip_prefix(last).is_some_and(|rest| {
                    ["ed", "ing", "er", "ers"].contains(&rest)
                }))
    }) || (last == 'e' && rest(cut) == Some("ing"))
        || (last == 'y' && rest(cut).is_some_and(|rest| ["ies", "ied", "ier"].contains(&rest)))
        // `running` leaves `runn`, which meets `run` and `runs`.
        || (cut.len() >= 3 && ends_doubled(base) && matches!(rest(cut), Some("" | "s")))
}

/// A question term and the base its inflections share, such as `hook` for
/// `hooks`. A line matches the term anywhere, or an inflection of its base as
/// a whole word or identifier part, so `hooks` meets `hook-codex` and
/// `set_hook`, but `notes` does not meet `not` or `Nothing`.
struct Needle {
    word: String,
    /// The base and whether `ed` or `ing` came off it, for a term that inflects.
    base: Option<(String, bool)>,
    /// What every form that matches starts with, to skip a line cheaply.
    prefix: String,
    prints: [Fingerprint; 2],
    /// Whether this term was typed directly by the user (or as a path/hyphen
    /// fragment), rather than synthesized only by splitting a code identifier.
    explicit: bool,
}

impl Needle {
    fn new(word: String, inflected: bool, explicit: bool) -> Self {
        let base = inflected.then(|| base(&word));
        let prefix = match &base {
            Some((base, _)) if base.ends_with(['e', 'y']) || ends_doubled(base) => {
                base[..base.len() - 1].to_owned()
            }
            Some((base, _)) => base.clone(),
            None => word.clone(),
        };
        Self {
            prints: [Fingerprint::new(&word), Fingerprint::new(&prefix)],
            word,
            base,
            prefix,
            explicit,
        }
    }

    fn possible(&self, fingerprint: Fingerprint) -> bool {
        self.prints.iter().any(|&print| fingerprint.includes(print))
    }

    /// Whether the file's name, such as `hooks.json`, holds the term. A
    /// directory is shared by every file under it, so only a term written as a
    /// path, such as `src/pack.rs`, is matched against the whole path.
    fn names(&self, file: &str) -> bool {
        let name = if self.word.contains('/') {
            file
        } else {
            Path::new(file)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(file)
        };
        self.occurs(&name.to_lowercase(), name)
    }

    /// `folded` is `text` in lower case.
    fn occurs(&self, folded: &str, text: &str) -> bool {
        if folded.contains(&self.word) {
            return true;
        }
        let Some((base, elided)) = &self.base else {
            return false;
        };
        folded.contains(&self.prefix)
            && words(text).any(|word| inflects(&word.to_lowercase(), base, *elided))
    }
}

/// Whether `base` ends in a doubled consonant, as `runn` from `running` does.
fn ends_doubled(base: &str) -> bool {
    let mut letters = base.chars().rev();
    match (letters.next(), letters.next()) {
        (Some(last), Some(before)) => {
            last == before && last.is_ascii_alphabetic() && !"aeiouy".contains(last)
        }
        _ => false,
    }
}

/// The words of `text` and the parts of each identifier: `hook-codex` gives
/// `hook` and `codex`, `set_hook` gives `set` and `hook`, and `HookCodex`
/// gives `HookCodex`, `Hook` and `Codex`.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .flat_map(|word| {
            let mut has_upper = false;
            let mut has_lower = false;
            for ch in word.chars() {
                has_upper |= ch.is_uppercase();
                has_lower |= ch.is_lowercase();
                if has_upper && has_lower {
                    break;
                }
            }
            if !(has_upper && has_lower) {
                return std::iter::once(word).chain(Vec::new());
            }
            let mut parts = Vec::new();
            let mut start = 0;
            let letters: Vec<(usize, char)> = word.char_indices().collect();
            for window in letters.windows(3) {
                let [(_, a), (at, b), (_, c)] = [window[0], window[1], window[2]];
                // `fooBar` splits before `B`, and `HTTPServer` before `S`.
                if (a.is_lowercase() && b.is_uppercase())
                    || (a.is_uppercase() && b.is_uppercase() && c.is_lowercase())
                {
                    parts.push(&word[start..at]);
                    start = at;
                }
            }
            if let [.., (_, a), (at, b)] = letters[..]
                && a.is_lowercase()
                && b.is_uppercase()
            {
                parts.push(&word[start..at]);
                start = at;
            }
            if start > 0 {
                parts.push(&word[start..]);
            }
            std::iter::once(word).chain(parts)
        })
}

/// How rare a term is among `total` files, from 1 for a term in every file to
/// 6 for one in under 1/32 of them. Names and text passages share this scale.
fn rarity(total: usize, documents: usize) -> usize {
    1 + ((total / documents.max(1)).max(1).ilog2() as usize).min(5)
}

/// The most that matching text adds to a rank, whether the text sits inside a
/// definition or in a file without one. Names, of definitions or of the file
/// that holds the text, count beyond it, so a long paragraph that mentions many
/// task words does not outrank code by length alone.
const TEXT_LIMIT: usize = 80;

/// Lines on which a term must recur for a file without definitions to be
/// about it, as a name would say. It must also be on one line in sixteen, so a
/// lockfile that lists a crate a few times among thousands of lines is not.
const RECURS: usize = 3;

struct Passage {
    score: usize,
    /// The part of `score` that the file's path earns.
    named: usize,
    /// In a file without definitions, the weight of the rarest term the file
    /// is about: one its name holds or that recurs on several of its lines.
    focus: usize,
    /// The weight of the rarest term on the best line.
    rarest: usize,
    /// Whether this passage matched at least one explicit user task term (or
    /// full code identifier) rather than only a split sub-word of an identifier.
    matched_explicit: bool,
    /// Whether an explicit task word or path fragment matched this file's exact
    /// name, stem, or path suffix (e.g. `README` -> `README.md`, `reference.md`).
    exact_file_named: bool,
    /// Whether this file is documentation/prose (Markdown, README, CHANGELOG, etc.).
    is_doc: bool,
    /// Whether this file is a top-level narrative summary (`CHANGELOG*` / `README*`).
    is_narrative_doc: bool,
    /// Whether the passage's primary line falls inside test/support code.
    in_support: bool,
    /// The line that best matches the question.
    location: Location,
    /// Up to three distinct matching lines, in file order.
    lines: Vec<(usize, String)>,
}

impl Passage {
    /// The rank of text that no definition encloses, on the scale of definitions.
    fn rank(&self) -> usize {
        self.named + self.score.saturating_sub(self.named).min(TEXT_LIMIT)
    }
}

fn file_name_and_stem(file: &str) -> (&str, &str) {
    let name = Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(file);
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    (name, stem)
}

fn is_idl_file(index: &Index, file: &str) -> bool {
    index.idl_language(file).is_some()
}

fn is_schema_file(index: &Index, file: &str) -> bool {
    is_idl_file(index, file) || Grammar::for_file(file) == Some(Grammar::Sql)
}

fn schema_language_aliases(index: &Index, file: &str) -> &'static [&'static str] {
    match index.idl_language(file) {
        Some(IdlLanguage::Protobuf) => &["proto", "protobuf", "grpc"],
        Some(IdlLanguage::GraphQl) => &["graphql", "gql"],
        Some(IdlLanguage::Prisma) => &["prisma"],
        Some(IdlLanguage::OpenApi) => &["openapi", "swagger", "endpoint"],
        Some(IdlLanguage::AsyncApi) => &["asyncapi", "event", "channel"],
        None if Grammar::for_file(file) == Some(Grammar::Sql) => &["sql"],
        None => &[],
    }
}

fn is_changelog_or_readme(file: &str) -> bool {
    if crate::map::language(file).is_some() {
        return false;
    }
    let (_, stem) = file_name_and_stem(file);
    stem.eq_ignore_ascii_case("changelog")
        || stem.eq_ignore_ascii_case("changes")
        || stem.eq_ignore_ascii_case("history")
        || stem.eq_ignore_ascii_case("readme")
}

fn is_doc_file(file: &str) -> bool {
    if crate::map::language(file).is_some() {
        return false;
    }
    let (name, stem) = file_name_and_stem(file);
    let ext = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    if matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdx" | "rst" | "adoc"
    ) {
        return true;
    }
    is_changelog_or_readme(file)
        || stem.eq_ignore_ascii_case("license")
        || stem.eq_ignore_ascii_case("copying")
        || stem.eq_ignore_ascii_case("contributing")
        || stem.eq_ignore_ascii_case("security")
        || stem.eq_ignore_ascii_case("agents")
        || stem.eq_ignore_ascii_case("claude")
}

/// Whether the task explicitly targets documentation / prose files (README,
/// CHANGELOG, Markdown, docs, guides, benchmarks, license, etc.).
fn mentions_docs(task: &str, explicit_words: &HashSet<String>) -> bool {
    const DOC_WORDS: &[&str] = &[
        "doc",
        "docs",
        "document",
        "documented",
        "documenting",
        "documentation",
        "readme",
        "changelog",
        "markdown",
        "mdx",
        "benchmark",
        "benchmarks",
        "comparison",
        "license",
        "contributing",
        "guide",
        "guides",
        "tutorial",
        "manual",
        "runbook",
        "faq",
    ];
    if explicit_words
        .iter()
        .any(|word| DOC_WORDS.contains(&word.as_str()))
    {
        return true;
    }
    task.split_whitespace().any(|piece| {
        let clean = piece
            .trim_matches(['\'', '"', '`', '(', ')', '[', ']', ',', ';', '?', '!', '.'])
            .to_ascii_lowercase();
        clean.ends_with(".md")
            || clean.ends_with(".markdown")
            || clean.ends_with(".mdx")
            || clean.split('/').any(|part| matches!(part, "docs" | "doc"))
    })
}

fn has_file_dot(fragment: &str) -> bool {
    fragment.split_once('.').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'))
            && b.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
    })
}

fn fallback_preview_lines(
    all_lines: &[&str],
    masked: &[bool],
    is_doc: bool,
) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    if is_doc {
        for (i, &line) in all_lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') && masked.get(i) != Some(&true) {
                out.push((i + 1, short(trimmed, 160)));
                if out.len() >= 3 {
                    return out;
                }
            }
        }
    }
    if out.is_empty() {
        for (i, &line) in all_lines.iter().enumerate() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && masked.get(i) != Some(&true) {
                out.push((i + 1, short(trimmed, 160)));
                if out.len() >= 3 {
                    break;
                }
            }
        }
    }
    out
}

struct PassageQuery<'a> {
    defined_files: &'a HashSet<&'a str>,
    support_spans: &'a HashMap<&'a str, Vec<(usize, usize)>>,
    words: &'a BTreeSet<String>,
    explicit_words: &'a HashSet<String>,
    question: &'a str,
    wants_docs: bool,
    wants_support: bool,
    failure_task: bool,
}

fn fold_lowercase_into(src: &str, dst: &mut String) {
    dst.clear();
    if src.is_ascii() {
        dst.reserve(src.len());
        for byte in src.bytes() {
            dst.push(byte.to_ascii_lowercase() as char);
        }
    } else {
        for ch in src.chars() {
            for lower in ch.to_lowercase() {
                dst.push(lower);
            }
        }
    }
}

// Trigram fingerprints cheaply eliminate impossible files, but a large file's
// fingerprint admits almost any short word, so term rarity is estimated from the
// lines actually read. Files whose name holds a question term are read first.
// In a file without definitions, such as configuration or prose, that name
// counts like a definition's name, since it says what the whole file is about,
// and so do terms that recur through the file. Matching lines then promote
// their enclosing definitions. Each task word's weight is also returned, keyed
// by the stem that definition names are matched by.
fn passages(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    query: &PassageQuery<'_>,
) -> (Vec<Passage>, BTreeMap<String, usize>) {
    let mut needles: Vec<Needle> = query
        .words
        .iter()
        .map(|word| Needle::new(word.clone(), true, query.explicit_words.contains(word)))
        .collect();
    for fragment in query
        .question
        .split_whitespace()
        .map(|s| s.trim_matches(['\'', '"', '`', '?', '.', ',']))
    {
        if fragment.len() > 2
            && (fragment.contains(['/', '-', ':']) || has_file_dot(fragment))
            && !needles.iter().any(|needle| needle.word == fragment)
        {
            needles.push(Needle::new(fragment.to_owned(), false, true));
        }
    }
    let total = index.fingerprints.len().max(1);
    let (needles, possible): (Vec<Needle>, Vec<usize>) = needles
        .into_iter()
        .map(|needle| {
            let documents = index
                .fingerprints
                .iter()
                .filter(|(file, print)| needle.possible(**print) || needle.names(file))
                .count();
            (needle, documents)
        })
        .filter(|&(_, documents)| documents > 0)
        .unzip();
    let mut files = Vec::new();
    for (file, &print) in &index.fingerprints {
        let (mut named, mut likely) = (0, 0);
        for (needle, &documents) in needles.iter().zip(&possible) {
            let weight = rarity(total, documents);
            if needle.names(file) {
                named += weight;
            }
            if needle.possible(print) {
                likely += weight;
            }
        }
        if named + likely > 0 {
            files.push((Reverse(named), Reverse(likely), file));
        }
    }
    files.sort_unstable();
    let mut read = Vec::new();
    let mut checked = vec![0; needles.len()];
    let mut found = vec![0; needles.len()];
    let mut named_found = vec![0; needles.len()];
    let mut folded = String::with_capacity(256);
    let mut covered: Vec<usize> = Vec::with_capacity(needles.len());
    for (_, _, file) in files.into_iter().take(96) {
        // A pack can run without approval, so credentials never reach it.
        if crate::lookup::chunks::is_secret_file(file) {
            continue;
        }
        let Some(cached) = cache.get_or_try_read(workspace, file) else {
            continue;
        };
        let text = cached.text.as_str();
        let all_lines: Vec<&str> = text.lines().collect();
        let masked = crate::lookup::chunks::secret_content_lines(file, &all_lines);
        // Definitions carry the names in source files, including a file entry
        // for most languages, so only a file without any is ranked by its name.
        let bare = !query.defined_files.contains(file.as_str());
        let named: Vec<usize> = if bare {
            (0..needles.len())
                .filter(|&n| needles[n].names(file))
                .collect()
        } else {
            Vec::new()
        };
        let mut counts = vec![0; needles.len()];
        let mut lines = Vec::new();
        let mut length = 0usize;
        for (i, &line) in all_lines.iter().enumerate() {
            length += 1;
            if masked.get(i) == Some(&true) {
                continue;
            }
            fold_lowercase_into(line, &mut folded);
            covered.clear();
            for (n, needle) in needles.iter().enumerate() {
                if needle.occurs(&folded, line) {
                    covered.push(n);
                    counts[n] += 1;
                }
            }
            if !covered.is_empty() {
                lines.push((i + 1, covered.clone(), line.trim().to_owned()));
            }
        }
        let print = index.fingerprints[file];
        for (n, needle) in needles.iter().enumerate() {
            let file_named = needle.names(file);
            if file_named {
                named_found[n] += 1;
            }
            if needle.possible(print) || file_named {
                checked[n] += 1;
                found[n] += usize::from(counts[n] > 0 || file_named);
            }
        }
        // A word in the file's directory is shared by every file there, as
        // `ctrlc` is by ctrlc/Cargo.toml and ctrlc/README.md, so recurring does
        // not make it what one of them is about.
        let directory = Path::new(file)
            .parent()
            .and_then(|path| path.to_str())
            .unwrap_or("");
        let directory_lower = if bare {
            directory.to_lowercase()
        } else {
            String::new()
        };
        let about: Vec<usize> = if bare {
            (0..needles.len())
                .filter(|&n| {
                    named.contains(&n)
                        || (counts[n] >= RECURS
                            && counts[n] * 16 >= length
                            && !needles[n].occurs(&directory_lower, directory))
                })
                .collect()
        } else {
            Vec::new()
        };
        let file_is_doc = is_doc_file(file);
        let fallback = if lines.is_empty() && bare && !named.is_empty() {
            fallback_preview_lines(&all_lines, &masked, file_is_doc)
        } else {
            Vec::new()
        };
        read.push((file, bare, named, about, lines, fallback));
    }
    // A term's file count is its fingerprint matches scaled by the share of
    // those that the files read confirmed. It is exact when all were read.
    let weights: Vec<usize> = (0..needles.len())
        .map(|n| {
            let documents = if checked[n] == 0 {
                possible[n]
            } else {
                let confirmed = found[n].max(named_found[n]);
                (possible[n] * confirmed).div_ceil(checked[n]).max(1)
            };
            16 * rarity(total, documents)
        })
        .collect();
    let damp_support = !query.wants_support && !query.failure_task;
    let mut ranked = Vec::new();
    for (file, bare, named, about, lines, fallback) in read {
        let file_is_doc = is_doc_file(file);
        let file_is_narrative_doc = is_changelog_or_readme(file);
        let file_is_support = crate::map::is_support_file(file);
        let spans = query.support_spans.get(file.as_str());
        let (fname, fstem) = file_name_and_stem(file);
        let file_lower = file.to_lowercase();
        let exact_file_named = bare
            && named.iter().any(|&n| {
                needles[n].explicit
                    && (needles[n].word.eq_ignore_ascii_case(fname)
                        || needles[n].word.eq_ignore_ascii_case(fstem)
                        || (needles[n].word.contains('/')
                            && file_lower.ends_with(&needles[n].word)))
            });
        let path_score: usize = named.iter().map(|&n| weights[n]).sum();
        let path_explicit = named.iter().any(|&n| needles[n].explicit);
        let focus = about.iter().map(|&n| weights[n]).max().unwrap_or(0);
        let mut scored: Vec<_> = lines
            .into_iter()
            .map(|(line, covered, text)| {
                let line_support = file_is_support
                    || spans
                        .is_some_and(|spans| spans.iter().any(|&(s, e)| (s..=e).contains(&line)));
                let raw_score = covered.iter().map(|&n| weights[n]).sum::<usize>() + path_score;
                let score = if damp_support && line_support {
                    (raw_score / 2).max(1)
                } else {
                    raw_score
                };
                let rarest = covered.iter().map(|&n| weights[n]).max().unwrap_or(0);
                let explicit = path_explicit || covered.iter().any(|&n| needles[n].explicit);
                let words = text
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|word| !word.is_empty())
                    .count();
                (score, words, line, rarest, explicit, line_support, text)
            })
            .collect();
        if scored.is_empty() {
            if exact_file_named && !fallback.is_empty() {
                let primary = fallback[0].0;
                ranked.push(Passage {
                    score: path_score,
                    named: path_score,
                    focus,
                    rarest: focus,
                    matched_explicit: true,
                    exact_file_named: true,
                    is_doc: file_is_doc,
                    is_narrative_doc: file_is_narrative_doc,
                    in_support: file_is_support,
                    location: Location {
                        file: file.clone(),
                        start: primary,
                        end: primary,
                    },
                    lines: fallback,
                });
            }
            continue;
        }
        let best = scored.iter().map(|&(score, ..)| score).max().unwrap_or(0);
        // Among the lines that match about as well as the best, show the ones
        // that say the most, so a configured command outranks the bare key
        // above it. Repeated lines show once.
        scored.retain(|&(score, ..)| score * 2 >= best);
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut distinct: HashSet<String> = HashSet::with_capacity(scored.len());
        scored.retain(|(.., text)| distinct.insert(text.clone()));
        scored.truncate(3);
        let (primary, rarest, primary_support) = (scored[0].2, scored[0].3, scored[0].5);
        let matched_explicit = path_explicit || scored.iter().any(|&(_, _, _, _, exp, _, _)| exp);
        let mut lines: Vec<_> = scored
            .into_iter()
            .map(|(_, _, line, _, _, _, text)| (line, short(&text, 160)))
            .collect();
        lines.sort();
        ranked.push(Passage {
            score: best,
            named: path_score,
            focus,
            rarest,
            matched_explicit,
            exact_file_named,
            is_doc: file_is_doc,
            is_narrative_doc: file_is_narrative_doc,
            in_support: primary_support,
            location: Location {
                file: file.clone(),
                start: primary,
                end: primary,
            },
            lines,
        });
    }
    let has_code = !query.defined_files.is_empty();
    let sort_score = |p: &Passage| -> usize {
        if query.wants_docs && p.is_doc && p.exact_file_named {
            p.score.saturating_add(200)
        } else if !query.wants_docs && has_code {
            if p.is_narrative_doc {
                p.score / 4
            } else if p.is_doc {
                p.score / 3
            } else {
                p.score
            }
        } else {
            p.score
        }
    };
    ranked.sort_by(|a, b| {
        sort_score(b)
            .cmp(&sort_score(a))
            .then_with(|| a.location.cmp(&b.location))
    });
    ranked.truncate(12);
    // Each task word's weight, by the stem that definition names are matched by.
    let mut by_stem = BTreeMap::<String, usize>::new();
    for (needle, &weight) in needles.iter().zip(&weights) {
        if needle.base.is_some() {
            let entry = by_stem.entry(stem(&needle.word)).or_default();
            *entry = (*entry).max(weight);
        }
    }
    (ranked, by_stem)
}

/// The best-matching line heads the passage, and the others follow in file order.
/// In a session, an unchanged passage shown before becomes a single line with
/// an exact `expand` pointer when that is shorter than reprinting the passage.
#[allow(clippy::too_many_arguments)]
fn show_text(
    workspace: &Workspace,
    index: &Index,
    cache: &mut SourceCache,
    shown_files: &mut BTreeSet<String>,
    hit: &Passage,
    report: &mut Report,
    memory: Option<&mut Memory>,
) {
    shown_files.insert(hit.location.file.clone());
    let file = display_path(&hit.location.file);
    let primary = hit.location.start;
    let mut lines = Vec::with_capacity(hit.lines.len());
    for (line, text) in hit.lines.iter().filter(|(line, _)| *line == primary) {
        lines.push(format!("Text {file}:{line} {text}"));
    }
    for (line, text) in hit.lines.iter().filter(|(line, _)| *line != primary) {
        lines.push(format!("    {line} | {text}"));
    }
    let Some(memory) = memory else {
        for line in &lines {
            report.line(line);
        }
        return;
    };
    let revision = cache
        .get_or_try_read(workspace, &hit.location.file)
        .map(|source| source.revision(&hit.location.file).to_owned())
        .unwrap_or_else(|| justless_core::text::revision_for(&hit.location.file, &[]));
    let first = hit.lines.first().map_or(primary, |(line, _)| *line);
    let last = hit.lines.last().map_or(primary, |(line, _)| *line);
    let line_list = hit
        .lines
        .iter()
        .map(|(line, _)| line.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let selector = hit
        .lines
        .iter()
        .map(|(line, _)| format!("L{line}"))
        .collect::<Vec<_>>()
        .join(",");
    let note = format!(
        "Text {file}:{line_list} · unchanged since you read it · {} expand {} {selector}",
        workspace.invocation().files,
        justless_core::workspace::shell_path(&hit.location.file),
    );
    let bytes: usize = lines.iter().map(|line| line.len() + 1).sum();
    if !lines.is_empty()
        && note.len() + 1 < bytes
        && memory.saw_excerpt(&hit.location.file, &revision, &lines)
    {
        let room = report.left();
        report.line(note);
        memory.count_saved(bytes.min(room), room.saturating_sub(report.left()));
        return;
    }
    let clipped = report.clipped;
    for line in &lines {
        report.line(line);
    }
    if !clipped && !lines.is_empty() {
        memory.showed(
            &hit.location.file,
            &revision,
            &crate::context::seen_names(index, &hit.location.file, first, last),
        );
    }
    if !report.clipped && !lines.is_empty() {
        memory.remember_excerpt(&hit.location.file, &revision, &lines);
    }
}

/// True when `def.qualified` already starts with `"{file}::"` (or equals
/// `file`), as Tree-sitter polyglot definitions do, so repeating `file` before
/// `:start-end` on the same line is redundant.
fn qualified_includes_file(def: &Definition) -> bool {
    let file = def.location.file.as_str();
    display_path(file) == file
        && (def.qualified == file
            || (def.qualified.starts_with(file) && def.qualified[file.len()..].starts_with("::")))
}

fn format_pack_location(def: &Definition, base: Option<&str>) -> String {
    if qualified_includes_file(def) {
        if def.location.start == def.location.end {
            format!(":{}", def.location.start)
        } else {
            format!(":{}-{}", def.location.start, def.location.end)
        }
    } else {
        format_location_with_base(&def.location, base)
    }
}

fn is_support_definition(def: &Definition) -> bool {
    def.test
        || def.qualified.contains("::tests::")
        || def.qualified.contains("::test::")
        || def.qualified.ends_with("::tests")
        || def.qualified.ends_with("::test")
        || crate::map::is_support_file(&def.location.file)
}

fn is_cross_language(index: &Index, left_file: &str, right_file: &str) -> bool {
    if left_file == right_file {
        return false;
    }
    (
        left_file.ends_with(".rs"),
        index.grammar(left_file),
        index.idl_language(left_file),
    ) != (
        right_file.ends_with(".rs"),
        index.grammar(right_file),
        index.idl_language(right_file),
    )
}

/// Priority tier for dependency-cone BFS edges so direct structural calls,
/// Rust trait-dispatch links, and cross-language HTTP/SQL/polyglot bridges
/// outrank weak imports/references.
fn cone_edge_tier(index: &Index, parent: &Definition, target: &Definition, edge: &Edge) -> usize {
    if is_trait_dispatch_edge(index, edge) {
        0
    } else if is_call(edge.kind) && !edge.inferred {
        if parent.kind == "trait" { 1 } else { 0 }
    } else if matches!(edge.kind, Kind::Route | Kind::Data)
        || is_cross_language(index, &parent.location.file, &target.location.file)
    {
        1
    } else if is_call(edge.kind) {
        2
    } else if !edge.inferred {
        3
    } else {
        4
    }
}

pub fn pack(
    workspace: &Workspace,
    index: &Index,
    task: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<()> {
    let (report, failure, files) = pack_report_with_files(workspace, index, task, cap, memory)?;
    let text = report.into_string();
    io::stdout().lock().write_all(text.as_bytes())?;
    if let Some((id, bytes)) = failure.filter(|(_, bytes)| *bytes > 0) {
        history::excerpts(workspace, &BTreeMap::from([(id, bytes)]));
    }
    history::record_graph_files(
        workspace,
        "pack",
        text.len() as u64,
        files.iter().map(String::as_str),
    );
    Ok(())
}

#[cfg(test)]
fn pack_report(
    workspace: &Workspace,
    index: &Index,
    task: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<(Report, Option<(String, u64)>)> {
    let (report, failure, _) = pack_report_with_files(workspace, index, task, cap, memory)?;
    Ok((report, failure))
}

type PackOutput = (Report, Option<(String, u64)>, BTreeSet<String>);

fn pack_report_with_files(
    workspace: &Workspace,
    index: &Index,
    task: &str,
    cap: usize,
    memory: Option<&mut Memory>,
) -> Result<PackOutput> {
    let mut cache = SourceCache::default();
    pack_report_with_cache(workspace, &mut cache, index, task, cap, memory)
}

struct DefMeta {
    lower: String,
    is_code: bool,
    single_term: bool,
    parts: Vec<String>,
}

struct ModuleExpansion {
    module_files: HashSet<String>,
    expanded_decls: HashSet<(String, usize)>,
    code_modules: Vec<(HashSet<usize>, HashSet<String>)>,
    promoted_from_code_mod: HashSet<usize>,
    promoted_schema_defs: HashSet<usize>,
    promoted_covers: HashMap<usize, usize>,
}

fn schema_kind_bonus(kind: &str) -> usize {
    match kind {
        "service" | "message" | "model" | "type" | "interface" | "input" | "union" | "table"
        | "view" | "endpoint" | "schema" | "channel" | "operation" => 12,
        "rpc" | "mutation" | "query" | "subscription" | "enum" | "scalar" | "fragment"
        | "trigger" | "function" | "procedure" => 8,
        _ => 0,
    }
}

fn module_kind_bonus(kind: &str) -> usize {
    match kind {
        "function" | "struct" | "enum" | "trait" | "trait alias" | "union" | "type" | "macro" => 12,
        "method" | "constructor" => 6,
        _ => 0,
    }
}

/// Expands matched file-backed Rust `pub mod foo;` declarations into their
/// backing module's concrete definitions, scoring members by task-term matches
/// in names/bodies/doc comments, direct task-matching callers and tests, and
/// external API usage.
#[allow(clippy::too_many_arguments)]
fn expand_rust_modules(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    words: &BTreeSet<String>,
    explicit_words: &HashSet<String>,
    names: &[DefMeta],
    pure_name_scores: &HashMap<usize, usize>,
    term_weights: &BTreeMap<String, usize>,
    diagnosed: &HashSet<usize>,
    wants_support: bool,
    failure_task: bool,
    ranks: &mut HashMap<usize, usize>,
    name_scores: &mut HashMap<usize, usize>,
    text_covers: &mut HashMap<usize, usize>,
) -> ModuleExpansion {
    let mut expansion = ModuleExpansion {
        module_files: HashSet::new(),
        expanded_decls: HashSet::new(),
        code_modules: Vec::new(),
        promoted_from_code_mod: HashSet::new(),
        promoted_schema_defs: HashSet::new(),
        promoted_covers: HashMap::new(),
    };
    let mut matched_mods: Vec<(usize, usize)> = ranks
        .iter()
        .filter_map(|(&id, &score)| {
            (score > 0 && index.definitions[id].kind == "module").then_some((id, score))
        })
        .collect();
    matched_mods.sort_by(|&(id_a, score_a), &(id_b, score_b)| {
        score_b.cmp(&score_a).then_with(|| id_a.cmp(&id_b))
    });

    let is_support = |id: usize| {
        if wants_support || failure_task || diagnosed.contains(&id) {
            return false;
        }
        !names[id].is_code && is_support_definition(&index.definitions[id])
    };

    let mut folded = String::with_capacity(256);
    for (mod_id, mod_score) in matched_mods {
        let Some(module_info) = index.rust_module_info(mod_id, |_| true) else {
            continue;
        };
        let non_mod_members: Vec<usize> = module_info
            .members
            .iter()
            .copied()
            .filter(|&m| index.definitions[m].kind != "module")
            .collect();
        let eligible: Vec<usize> = if !non_mod_members.is_empty() {
            non_mod_members
        } else {
            module_info
                .members
                .iter()
                .copied()
                .filter(|&m| {
                    let def = &index.definitions[m];
                    !is_support_definition(def) && index.rust_module_info(m, |_| true).is_none()
                })
                .collect()
        };
        if eligible.is_empty() {
            continue;
        }
        let prod_members: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&m| !is_support(m))
            .collect();
        let candidate_ids: Vec<usize> = if !prod_members.is_empty() {
            prod_members
        } else {
            eligible
        };

        let mod_def = &index.definitions[mod_id];
        let mod_is_code = names[mod_id].is_code;
        let mod_name = mod_def
            .qualified
            .rsplit("::")
            .next()
            .unwrap_or(&mod_def.qualified);
        let mod_stems: HashSet<String> = terms(mod_name).into_iter().map(|t| stem(&t)).collect();
        let mod_cover = names[mod_id]
            .parts
            .iter()
            .filter_map(|part| term_weights.get(part))
            .copied()
            .max()
            .unwrap_or(0);

        let mut module_ids: HashSet<usize> = module_info.members.iter().copied().collect();
        module_ids.insert(mod_id);
        if mod_is_code || mod_score >= 32 {
            expansion
                .module_files
                .extend(module_info.files.iter().cloned());
        }
        if mod_is_code {
            expansion
                .code_modules
                .push((module_ids.clone(), mod_stems.clone()));
        }

        let other_needles: Vec<(Needle, usize)> = words
            .iter()
            .filter(|word| !mod_stems.contains(&stem(word)))
            .map(|word| {
                let weight = term_weights.get(&stem(word)).copied().unwrap_or(32);
                (
                    Needle::new(word.clone(), true, explicit_words.contains(word)),
                    weight,
                )
            })
            .collect();
        let has_other_terms = !other_needles.is_empty();

        let mut body_scores: HashMap<usize, usize> = HashMap::new();
        let mut body_rarest: HashMap<usize, usize> = HashMap::new();
        if has_other_terms {
            let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
            for &m in &candidate_ids {
                by_file
                    .entry(index.definitions[m].location.file.as_str())
                    .or_default()
                    .push(m);
            }
            for (file, members_in_file) in by_file {
                if crate::lookup::chunks::is_secret_file(file) {
                    continue;
                }
                let Some(cached) = cache.get_or_try_read(workspace, file) else {
                    continue;
                };
                let all_lines: Vec<&str> = cached.text.lines().collect();
                let masked = crate::lookup::chunks::secret_content_lines(file, &all_lines);
                let mut line_hits: Vec<(usize, Vec<usize>)> = Vec::new();
                for (i, &line) in all_lines.iter().enumerate() {
                    if masked.get(i) == Some(&true) {
                        continue;
                    }
                    fold_lowercase_into(line, &mut folded);
                    let mut matched = Vec::new();
                    for (idx, (needle, _)) in other_needles.iter().enumerate() {
                        if needle.occurs(&folded, line) {
                            matched.push(idx);
                        }
                    }
                    if !matched.is_empty() {
                        line_hits.push((i + 1, matched));
                    }
                }
                if line_hits.is_empty() {
                    continue;
                }
                for m in members_in_file {
                    let span = &index.definitions[m].location;
                    let mut seen_needles: HashSet<usize> = HashSet::new();
                    for (line_no, matched) in &line_hits {
                        if *line_no >= span.start && *line_no <= span.end {
                            seen_needles.extend(matched.iter().copied());
                        }
                    }
                    if !seen_needles.is_empty() {
                        let sum: usize = seen_needles.iter().map(|&idx| other_needles[idx].1).sum();
                        let rarest = seen_needles
                            .iter()
                            .map(|&idx| other_needles[idx].1)
                            .max()
                            .unwrap_or(0);
                        body_scores.insert(m, sum.min(TEXT_LIMIT));
                        body_rarest.insert(m, rarest);
                    }
                }
            }
        }

        // Propagate signal from tests inside the module whose own name matches
        // non-module task terms (e.g. `outline_retry_bypass_and_client_state_isolation`)
        // to the production symbols those tests call or reference.
        let mut test_signal: HashMap<usize, usize> = HashMap::new();
        if has_other_terms {
            for &member_id in &module_info.members {
                if !is_support_definition(&index.definitions[member_id]) {
                    continue;
                }
                let matches_other = names[member_id].is_code
                    || names[member_id]
                        .parts
                        .iter()
                        .any(|part| !mod_stems.contains(part));
                if !matches_other {
                    continue;
                }
                for edge in index.outgoing(member_id) {
                    if module_ids.contains(&edge.to)
                        && !is_support_definition(&index.definitions[edge.to])
                    {
                        let bonus = if is_call(edge.kind) { 48 } else { 24 };
                        let entry = test_signal.entry(edge.to).or_default();
                        *entry = (*entry).max(bonus);
                    }
                }
            }
        }

        struct MemberScore {
            id: usize,
            own_name: usize,
            own_non_mod_name: bool,
            body: usize,
            body_rarest: usize,
            task_caller: usize,
            test_sig: usize,
            ext_usage: usize,
            ext_total: usize,
            kind_bonus: usize,
            direct_signal: usize,
            affinity: usize,
        }

        let mut scored: Vec<MemberScore> = Vec::with_capacity(candidate_ids.len());
        for &m in &candidate_ids {
            let def = &index.definitions[m];
            let mut ext_calls = 0usize;
            let mut ext_refs = 0usize;
            let mut task_callers: HashSet<usize> = HashSet::new();
            for edge in index.incoming(m) {
                let external = match edge.from {
                    Some(from) => !module_ids.contains(&from),
                    None => !module_info.files.contains(&edge.location.file),
                };
                if !external {
                    continue;
                }
                if let Some(from) = edge.from {
                    if is_support_definition(&index.definitions[from]) {
                        continue;
                    }
                    if names[from].is_code
                        || names[from]
                            .parts
                            .iter()
                            .any(|part| !mod_stems.contains(part))
                    {
                        task_callers.insert(from);
                    }
                }
                if is_call(edge.kind) {
                    ext_calls += 1;
                } else {
                    ext_refs += 1;
                }
            }
            let mut body = body_scores.get(&m).copied().unwrap_or(0);
            let mut rarest = body_rarest.get(&m).copied().unwrap_or(0);
            // Thin public wrappers (e.g. `evaluate_workspace` -> `evaluate_workspace_inner`)
            // inherit body relevance from internal module helpers they call.
            if ext_calls + ext_refs > 0 {
                for edge in index.outgoing(m) {
                    if is_call(edge.kind)
                        && !edge.inferred
                        && module_ids.contains(&edge.to)
                        && let Some(&callee_body) = body_scores.get(&edge.to)
                    {
                        body = body.max(callee_body * 3 / 4);
                        if let Some(&callee_rarest) = body_rarest.get(&edge.to) {
                            rarest = rarest.max(callee_rarest);
                        }
                    }
                }
            }
            let own_non_mod_name =
                names[m].is_code || names[m].parts.iter().any(|part| !mod_stems.contains(part));
            let own_name = if own_non_mod_name {
                pure_name_scores.get(&m).copied().unwrap_or(0)
            } else {
                0
            };
            let task_caller = task_callers.len().min(3) * 28;
            let ext_total = ext_calls + ext_refs;
            let test_sig = if ext_total > 0 || body > 0 || own_non_mod_name {
                test_signal.get(&m).copied().unwrap_or(0)
            } else {
                0
            };
            let ext_usage = ext_calls.min(4) * 16 + ext_refs.min(6) * 6;
            let kind_bonus = module_kind_bonus(&def.kind);
            let direct_signal = own_name + body + task_caller + test_sig;
            let affinity = direct_signal + ext_usage + kind_bonus;
            scored.push(MemberScore {
                id: m,
                own_name,
                own_non_mod_name,
                body,
                body_rarest: rarest,
                task_caller,
                test_sig,
                ext_usage,
                ext_total,
                kind_bonus,
                direct_signal,
                affinity,
            });
        }

        scored.sort_by(|a, b| {
            let def_a = &index.definitions[a.id];
            let def_b = &index.definitions[b.id];
            (
                Reverse(has_other_terms && a.direct_signal > 0),
                Reverse(a.affinity),
                Reverse(a.ext_total),
                def_a.location.file.as_str(),
                def_a.location.start,
                a.id,
            )
                .cmp(&(
                    Reverse(has_other_terms && b.direct_signal > 0),
                    Reverse(b.affinity),
                    Reverse(b.ext_total),
                    def_b.location.file.as_str(),
                    def_b.location.start,
                    b.id,
                ))
        });

        let any_direct = has_other_terms && scored.iter().any(|c| c.direct_signal > 0);
        let mod_base = if mod_is_code {
            mod_score.min(200)
        } else {
            mod_score / 2
        };
        let mut promoted_count = 0usize;
        for c in &scored {
            let selected = if any_direct {
                (promoted_count < 4 && c.direct_signal > 0) || c.own_non_mod_name
            } else {
                promoted_count < 4
            };
            if !selected {
                continue;
            }
            promoted_count += 1;
            let module_signal = if any_direct {
                (c.body + c.task_caller + c.test_sig + c.ext_usage / 2 + c.kind_bonus).min(120)
            } else {
                (c.ext_usage + c.kind_bonus).min(80)
            };
            let promoted_score = c.own_name + mod_base + module_signal;
            let rank_entry = ranks.entry(c.id).or_default();
            *rank_entry = (*rank_entry).max(promoted_score);
            let name_entry = name_scores.entry(c.id).or_default();
            *name_entry = (*name_entry).max(promoted_score);
            if c.body_rarest > 0 {
                let cov = text_covers.entry(c.id).or_default();
                *cov = (*cov).max(c.body_rarest);
            }
            if mod_is_code {
                expansion.promoted_from_code_mod.insert(c.id);
            }
            if mod_cover > 0 {
                let cov = expansion.promoted_covers.entry(c.id).or_default();
                *cov = (*cov).max(mod_cover);
            }
        }

        expansion
            .expanded_decls
            .insert((mod_def.location.file.clone(), mod_def.declaration));
        ranks.remove(&mod_id);
        name_scores.remove(&mod_id);
    }

    expansion
}

/// Expands matched schema `[file]` wrappers (`.proto`, `.graphql`/`.gql`,
/// `.prisma`, `.sql`) into their concrete schema definitions so tasks naming
/// a schema file or IDL language lead with real schema symbols and walk
/// cross-language callers instead of stopping at a bare `[file]` header.
#[allow(clippy::too_many_arguments)]
fn expand_schema_files(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    words: &BTreeSet<String>,
    explicit_words: &HashSet<String>,
    stems: &HashSet<String>,
    names: &[DefMeta],
    pure_name_scores: &HashMap<usize, usize>,
    term_weights: &BTreeMap<String, usize>,
    ranks: &mut HashMap<usize, usize>,
    name_scores: &mut HashMap<usize, usize>,
    text_covers: &mut HashMap<usize, usize>,
    expansion: &mut ModuleExpansion,
) {
    let mut matched_files: Vec<(usize, usize)> = ranks
        .iter()
        .filter_map(|(&id, &score)| {
            let def = &index.definitions[id];
            (score > 0 && def.kind == "file" && is_schema_file(index, &def.location.file))
                .then_some((id, score))
        })
        .collect();
    matched_files.sort_by(|&(id_a, score_a), &(id_b, score_b)| {
        score_b.cmp(&score_a).then_with(|| id_a.cmp(&id_b))
    });

    let mut folded = String::with_capacity(256);
    for (file_id, file_score) in matched_files {
        let file = index.definitions[file_id].location.file.as_str();
        let members: Vec<usize> = index
            .at(&Location {
                file: file.to_owned(),
                start: 0,
                end: usize::MAX,
            })
            .into_iter()
            .filter(|&id| id != file_id && index.definitions[id].kind != "file")
            .collect();
        if members.is_empty() {
            continue;
        }

        let aliases = schema_language_aliases(index, file);
        let lang_matched = aliases
            .iter()
            .any(|alias| words.contains(*alias) || stems.contains(*alias));
        let (fname, fstem) = file_name_and_stem(file);
        let exact_file_named = explicit_words
            .iter()
            .any(|w| w.eq_ignore_ascii_case(fname) || w.eq_ignore_ascii_case(fstem));
        let explicit_schema_target = lang_matched || stems.contains("schema") || exact_file_named;

        let mut file_stems: HashSet<String> = terms(file).into_iter().map(|t| stem(&t)).collect();
        for alias in aliases {
            file_stems.insert(stem(alias));
        }
        file_stems.insert("schema".to_owned());

        let file_cover = names[file_id]
            .parts
            .iter()
            .filter_map(|part| term_weights.get(part))
            .chain(
                aliases
                    .iter()
                    .filter(|alias| words.contains(**alias) || stems.contains(**alias))
                    .filter_map(|alias| term_weights.get(&stem(alias))),
            )
            .copied()
            .max()
            .unwrap_or(0);

        let other_needles: Vec<(Needle, usize)> = words
            .iter()
            .filter(|word| !file_stems.contains(&stem(word)))
            .map(|word| {
                let weight = term_weights.get(&stem(word)).copied().unwrap_or(32);
                (
                    Needle::new(word.clone(), true, explicit_words.contains(word)),
                    weight,
                )
            })
            .collect();
        let has_other_terms = !other_needles.is_empty();

        let mut body_scores: HashMap<usize, usize> = HashMap::new();
        let mut body_rarest: HashMap<usize, usize> = HashMap::new();
        if has_other_terms
            && !crate::lookup::chunks::is_secret_file(file)
            && let Some(cached) = cache.get_or_try_read(workspace, file)
        {
            let all_lines: Vec<&str> = cached.text.lines().collect();
            let masked = crate::lookup::chunks::secret_content_lines(file, &all_lines);
            let mut line_hits: Vec<(usize, Vec<usize>)> = Vec::new();
            for (i, &line) in all_lines.iter().enumerate() {
                if masked.get(i) == Some(&true) {
                    continue;
                }
                fold_lowercase_into(line, &mut folded);
                let mut matched = Vec::new();
                for (idx, (needle, _)) in other_needles.iter().enumerate() {
                    if needle.occurs(&folded, line) {
                        matched.push(idx);
                    }
                }
                if !matched.is_empty() {
                    line_hits.push((i + 1, matched));
                }
            }
            if !line_hits.is_empty() {
                for &m in &members {
                    let span = &index.definitions[m].location;
                    let mut seen_needles: HashSet<usize> = HashSet::new();
                    for (line_no, matched) in &line_hits {
                        if *line_no >= span.start && *line_no <= span.end {
                            seen_needles.extend(matched.iter().copied());
                        }
                    }
                    if !seen_needles.is_empty() {
                        let sum: usize = seen_needles.iter().map(|&idx| other_needles[idx].1).sum();
                        let rarest = seen_needles
                            .iter()
                            .map(|&idx| other_needles[idx].1)
                            .max()
                            .unwrap_or(0);
                        body_scores.insert(m, sum.min(TEXT_LIMIT));
                        body_rarest.insert(m, rarest);
                    }
                }
            }
        }

        struct SchemaMemberScore {
            id: usize,
            own_name: usize,
            own_non_file_name: bool,
            body: usize,
            body_rarest: usize,
            ext_usage: usize,
            ext_total: usize,
            kind_bonus: usize,
            direct_signal: usize,
            affinity: usize,
        }

        let mut scored: Vec<SchemaMemberScore> = Vec::with_capacity(members.len());
        for &m in &members {
            let def = &index.definitions[m];
            let mut ext_cross = 0usize;
            let mut ext_same = 0usize;
            for edge in index.incoming(m) {
                let Some(from) = edge.from else {
                    continue;
                };
                let from_def = &index.definitions[from];
                if from_def.location.file == file || is_support_definition(from_def) {
                    continue;
                }
                if is_cross_language(index, file, &from_def.location.file) {
                    ext_cross += 1;
                } else {
                    ext_same += 1;
                }
            }
            let own_non_file_name =
                names[m].is_code || names[m].parts.iter().any(|part| !file_stems.contains(part));
            let own_name = pure_name_scores.get(&m).copied().unwrap_or(0);
            let body = body_scores.get(&m).copied().unwrap_or(0);
            let rarest = body_rarest.get(&m).copied().unwrap_or(0);
            let kind_match = if stems.contains(&stem(&def.kind)) {
                24
            } else {
                0
            };
            let kind_bonus = schema_kind_bonus(&def.kind) + kind_match;
            let ext_total = ext_cross + ext_same;
            let ext_usage = ext_cross.min(4) * 16 + ext_same.min(4) * 8;
            let direct_signal = if own_non_file_name { own_name } else { 0 } + body + kind_match;
            let affinity = direct_signal + ext_usage + kind_bonus;
            scored.push(SchemaMemberScore {
                id: m,
                own_name,
                own_non_file_name,
                body,
                body_rarest: rarest,
                ext_usage,
                ext_total,
                kind_bonus,
                direct_signal,
                affinity,
            });
        }

        scored.sort_by(|a, b| {
            let def_a = &index.definitions[a.id];
            let def_b = &index.definitions[b.id];
            (
                Reverse(has_other_terms && a.direct_signal > 0),
                Reverse(a.affinity),
                Reverse(a.ext_total),
                def_a.location.start,
                a.id,
            )
                .cmp(&(
                    Reverse(has_other_terms && b.direct_signal > 0),
                    Reverse(b.affinity),
                    Reverse(b.ext_total),
                    def_b.location.start,
                    b.id,
                ))
        });

        let any_direct = has_other_terms && scored.iter().any(|c| c.direct_signal > 0);
        let mut promoted_count = 0usize;
        for c in &scored {
            let selected = if any_direct {
                (promoted_count < 4 && c.direct_signal > 0) || c.own_non_file_name
            } else {
                promoted_count < 4
            };
            if !selected {
                continue;
            }
            promoted_count += 1;
            let promoted_score = if explicit_schema_target {
                let file_base = file_score.min(140);
                let member_signal = if any_direct {
                    (c.body + c.kind_bonus + c.ext_usage / 2).min(96)
                } else {
                    (c.ext_usage + c.kind_bonus).min(80)
                };
                c.own_name + file_base + member_signal
            } else {
                c.own_name.max(file_score / 2)
            };
            let rank_entry = ranks.entry(c.id).or_default();
            *rank_entry = (*rank_entry).max(promoted_score);
            let name_entry = name_scores.entry(c.id).or_default();
            *name_entry = (*name_entry).max(promoted_score);
            if c.body_rarest > 0 {
                let cov = text_covers.entry(c.id).or_default();
                *cov = (*cov).max(c.body_rarest);
            }
            if explicit_schema_target {
                expansion.promoted_schema_defs.insert(c.id);
                if file_cover > 0 {
                    let cov = expansion.promoted_covers.entry(c.id).or_default();
                    *cov = (*cov).max(file_cover);
                }
            }
        }

        if promoted_count > 0 {
            if explicit_schema_target {
                expansion.module_files.insert(file.to_owned());
            }
            ranks.remove(&file_id);
            name_scores.remove(&file_id);
        }
    }
}

/// Boosts production definitions that directly connect in the dependency graph
/// to an expanded code module or to another matching symbol covering
/// complementary task terms, so callers/callees in the real dependency cone
/// outrank unrelated same-word symbols elsewhere in the repository.
#[allow(clippy::too_many_arguments)]
fn apply_cone_boost(
    index: &Index,
    names: &[DefMeta],
    pure_name_scores: &HashMap<usize, usize>,
    diagnosed: &HashSet<usize>,
    expansion: &ModuleExpansion,
    wants_support: bool,
    failure_task: bool,
    ranks: &mut HashMap<usize, usize>,
) {
    let is_support = |id: usize| {
        if wants_support || failure_task || diagnosed.contains(&id) {
            return false;
        }
        !names[id].is_code && is_support_definition(&index.definitions[id])
    };
    let mut deltas: Vec<(usize, usize)> = Vec::new();
    for &cand_id in ranks.keys() {
        if is_support(cand_id) {
            continue;
        }
        let own_name = pure_name_scores.get(&cand_id).copied().unwrap_or(0);
        if own_name == 0 {
            continue;
        }
        let cand_parts = &names[cand_id].parts;
        let cand_is_idl = is_idl_file(index, &index.definitions[cand_id].location.file);
        let cone_edge = |edge: &Edge, other: usize| {
            !edge.inferred
                || is_trait_dispatch_edge(index, edge)
                || matches!(edge.kind, Kind::Route | Kind::Data)
                || cand_is_idl != is_idl_file(index, &index.definitions[other].location.file)
        };
        let mut boost = 0usize;
        let adjacent = index
            .incoming(cand_id)
            .filter_map(|edge| {
                edge.from
                    .filter(|&from| cone_edge(edge, from))
                    .map(|from| (from, edge))
            })
            .chain(
                index
                    .outgoing(cand_id)
                    .filter(|edge| cone_edge(edge, edge.to))
                    .map(|edge| (edge.to, edge)),
            );
        for (other, edge) in adjacent {
            if other == cand_id {
                continue;
            }
            let cross_idl =
                cand_is_idl != is_idl_file(index, &index.definitions[other].location.file);
            let strong_edge = is_call(edge.kind)
                || is_trait_dispatch_edge(index, edge)
                || matches!(edge.kind, Kind::Route | Kind::Data)
                || cross_idl;
            for (mod_members, mod_stems) in &expansion.code_modules {
                if !mod_members.contains(&cand_id)
                    && mod_members.contains(&other)
                    && (names[cand_id].is_code
                        || cand_parts.iter().any(|part| !mod_stems.contains(part)))
                {
                    boost = boost.max(if strong_edge { 100 } else { 88 });
                }
            }
            let other_promoted = expansion.promoted_schema_defs.contains(&other);
            if !is_support(other)
                && (names[other].is_code
                    || diagnosed.contains(&other)
                    || other_promoted
                    || pure_name_scores.get(&other).copied().unwrap_or(0) > 0)
            {
                let other_parts = &names[other].parts;
                let route_cross = edge.kind == Kind::Route;
                let other_has_new = names[other].is_code
                    || diagnosed.contains(&other)
                    || other_promoted
                    || route_cross
                    || other_parts.iter().any(|part| !cand_parts.contains(part));
                let cand_has_new = names[cand_id].is_code
                    || route_cross
                    || cand_parts.iter().any(|part| !other_parts.contains(part));
                if other_has_new && cand_has_new {
                    boost = boost.max(if strong_edge { 64 } else { 40 });
                }
            }
        }
        if boost > 0 {
            deltas.push((cand_id, boost));
        }
    }
    for (id, delta) in deltas {
        *ranks.entry(id).or_default() += delta;
    }
}

fn pack_report_with_cache(
    workspace: &Workspace,
    cache: &mut SourceCache,
    index: &Index,
    task: &str,
    cap: usize,
    mut memory: Option<&mut Memory>,
) -> Result<PackOutput> {
    ensure!(!task.trim().is_empty(), "provide a task or symbol");
    let (words, explicit_words) = task_terms(task);
    let question = task.to_lowercase();
    let wants_docs = mentions_docs(task, &explicit_words);
    let changes = changed_files(workspace);
    let failure_task = ["fail", "error", "panic", "diagnos", "regress"]
        .iter()
        .any(|term| question.contains(term));
    // A definition ranks by the task words its name covers, weighted by how few
    // names share each word, so `update_order_book` outranks `Order` for "where
    // is the order book updated?". A name the task spells as code ranks first.
    let stems: HashSet<String> = words.iter().map(|word| stem(word)).collect();
    let (code_names, all_caps) = identifiers(task);
    let is_code_name =
        |name: &str, lower: &str| code_names.contains(lower) || all_caps.contains(name);
    let wants_trait = stems.contains("trait")
        || stems.contains("implement")
        || stems.contains("implementation")
        || stems.contains("implementor")
        || words.iter().any(|word| word.starts_with("impl"));
    let wants_support = words.iter().any(|word| {
        matches!(
            word.as_str(),
            "test"
                | "tests"
                | "testing"
                | "bench"
                | "benchmark"
                | "benchmarks"
                | "fixture"
                | "fixtures"
                | "script"
                | "scripts"
                | "example"
                | "examples"
        )
    });

    let mut defined_files: HashSet<&str> = HashSet::with_capacity(index.files.len());
    let mut support_spans: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    let mut names: Vec<DefMeta> = Vec::with_capacity(index.definitions.len());
    let mut frequency: HashMap<String, usize> = HashMap::new();
    for def in &index.definitions {
        defined_files.insert(def.location.file.as_str());
        if is_support_definition(def) {
            support_spans
                .entry(def.location.file.as_str())
                .or_default()
                .push((def.location.start, def.location.end));
        }
        let name = def.qualified.rsplit("::").next().unwrap_or(&def.qualified);
        let lower = name.to_lowercase();
        let is_code = is_code_name(name, &lower);
        let name_terms = terms(name);
        let single_term = name_terms.len() == 1;
        let mut parts_set = BTreeSet::new();
        for part in &name_terms {
            let stemmed = stem(part);
            if stems.contains(&stemmed) {
                parts_set.insert(stemmed);
            }
        }
        let parts: Vec<String> = parts_set.into_iter().collect();
        for part in &parts {
            *frequency.entry(part.clone()).or_default() += 1;
        }
        names.push(DefMeta {
            lower,
            is_code,
            single_term,
            parts,
        });
    }
    let total = index.definitions.len().max(1);
    let weight = |part: &str| rarity(total, frequency.get(part).copied().unwrap_or(0) + 1);
    let mut file_hits_cache: HashMap<&str, usize> = HashMap::new();
    let mut ranks: HashMap<usize, usize> = HashMap::new();
    let mut name_scores: HashMap<usize, usize> = HashMap::new();
    let mut pure_name_scores: HashMap<usize, usize> = HashMap::new();
    for (id, (def, meta)) in index.definitions.iter().zip(&names).enumerate() {
        if crate::lookup::chunks::is_secret_file(&def.location.file) {
            continue;
        }
        let container = matches!(def.kind.as_str(), "module" | "file");
        let name_stem = stem(&meta.lower);
        let exact = if meta.is_code {
            400
        } else if words.contains(&meta.lower) || (meta.single_term && stems.contains(&name_stem)) {
            16 * weight(&name_stem)
        } else {
            0
        } / if container { 2 } else { 1 };
        let covered: usize = meta.parts.iter().map(|part| 16 * weight(part)).sum();
        let breadth = 40 * meta.parts.len().saturating_sub(1);
        let pure_name = exact + covered + breadth;
        if pure_name > 0 {
            pure_name_scores.insert(id, pure_name);
        }
        let file_hits = *file_hits_cache
            .entry(def.location.file.as_str())
            .or_insert_with(|| {
                terms(&def.location.file)
                    .iter()
                    .filter(|part| stems.contains(&stem(part)))
                    .count()
            });
        let schema_aliases = schema_language_aliases(index, &def.location.file);
        let schema_lang_hit = !schema_aliases.is_empty()
            && schema_aliases
                .iter()
                .any(|alias| words.contains(*alias) || stems.contains(*alias));
        let schema_bonus = if schema_aliases.is_empty() {
            0
        } else if !container && pure_name > 0 {
            let lang = if schema_lang_hit {
                32
            } else if stems.contains("schema") {
                20
            } else {
                0
            };
            let kind = if stems.contains(&stem(&def.kind)) {
                24
            } else {
                0
            };
            lang + kind
        } else if def.kind == "file" && schema_lang_hit {
            32
        } else {
            0
        };
        let trait_bonus = if def.kind == "trait" && pure_name > 0 && wants_trait {
            24
        } else {
            0
        };
        let mut score = pure_name + file_hits * 3 + schema_bonus + trait_bonus;
        if score > 0 || (changes.contains(&def.location.file) && question.contains("chang")) {
            score += usize::from(changes.contains(&def.location.file)) * 4;
            ranks.insert(id, score);
            name_scores.insert(id, score);
        }
    }
    let passage_query = PassageQuery {
        defined_files: &defined_files,
        support_spans: &support_spans,
        words: &words,
        explicit_words: &explicit_words,
        question: &question,
        wants_docs,
        wants_support,
        failure_task,
    };
    let (passages, term_weights) = passages(workspace, cache, index, &passage_query);
    // A matching line promotes the definitions around it, except the one it
    // declares, whose name has already been scored. Text that no definition
    // encloses, such as configuration or prose, ranks on the same scale as
    // definitions and leads when it ranks higher.
    let mut standalone = Vec::new();
    let mut text_covers: HashMap<usize, usize> = HashMap::new();
    for (at, hit) in passages.iter().enumerate() {
        let enclosing = index.at(&hit.location);
        if enclosing
            .iter()
            .all(|&id| matches!(index.definitions[id].kind.as_str(), "file" | "module"))
        {
            standalone.push(at);
        }
        for id in enclosing {
            if index.definitions[id].declaration != hit.location.start {
                *ranks.entry(id).or_default() += hit.score.min(TEXT_LIMIT);
                let said = text_covers.entry(id).or_default();
                *said = hit.rarest.max(*said);
            }
        }
    }
    // A file about a task word comes before a line that only mentions some.
    // On an explicit docs task, explicitly named doc files lead first.
    standalone.sort_by_key(|&at| {
        let hit = &passages[at];
        let doc_lead_tier = if wants_docs && hit.is_doc && hit.exact_file_named {
            0usize
        } else if wants_docs && hit.is_doc {
            1
        } else if !wants_docs && hit.is_doc {
            3
        } else {
            2
        };
        (doc_lead_tier, Reverse(hit.rank() + hit.focus))
    });
    let mut report = Report::new(cap);
    let mut diagnosed: HashSet<usize> = HashSet::new();
    let mut found_run = false;
    // The recorded failure shown, and the bytes printed about it.
    let mut failure = None;
    let mut latest: HashSet<String> = HashSet::new();
    let mut shown_files: BTreeSet<String> = BTreeSet::new();
    for run in history::records(workspace, false)?.take(25) {
        let run = run?;
        // A search that found nothing exits 1, and its matches are not diagnostics.
        if (!run.command_key.is_empty() && !latest.insert(run.command_key.clone()))
            || run.status == 0
            || matches!(run.summary.kind.as_str(), "search" | "listing")
        {
            continue;
        }
        let relevant = run.diagnostics.iter().any(|d| {
            index
                .at(&d.location)
                .iter()
                .any(|id| ranks.get(id).is_some_and(|&score| score >= 16))
        });
        if !failure_task && !relevant {
            continue;
        }
        // The lines about the run retrieve its output again; the source does not.
        let (room, mut source) = (report.left(), 0);
        report.line(format!(
            "Recorded {} failure: {} (exit {})",
            run.family, run.id, run.status
        ));
        for d in run.diagnostics.iter().take(3) {
            let stale =
                run.source_digests.get(&d.location.file) != index.files.get(&d.location.file);
            report.line(format!(
                "  {}:{} -> {}{}",
                d.stream.name(),
                d.log_line,
                d.location,
                if stale { " [source changed]" } else { "" }
            ));
            if let Ok(lines) = justless_state::capture::diagnostic_excerpt(
                &workspace.state.join("runs").join(&run.id),
                d,
            ) {
                for line in lines.into_iter().skip(2).take(3) {
                    report.line(line);
                }
            }
            if !stale {
                let before = report.left();
                excerpt(
                    workspace,
                    index,
                    cache,
                    &mut shown_files,
                    &d.location.file,
                    d.location.start,
                    d.location.start,
                    &mut report,
                    memory.as_deref_mut(),
                );
                source += before.saturating_sub(report.left());
                for id in index.at(&d.location) {
                    *ranks.entry(id).or_default() += 90;
                    diagnosed.insert(id);
                }
            }
        }
        let shown = room.saturating_sub(report.left()).saturating_sub(source);
        failure = Some((run.id.clone(), shown as u64));
        found_run = true;
        break;
    }
    let mut expansion = expand_rust_modules(
        workspace,
        cache,
        index,
        &words,
        &explicit_words,
        &names,
        &pure_name_scores,
        &term_weights,
        &diagnosed,
        wants_support,
        failure_task,
        &mut ranks,
        &mut name_scores,
        &mut text_covers,
    );
    expand_schema_files(
        workspace,
        cache,
        index,
        &words,
        &explicit_words,
        &stems,
        &names,
        &pure_name_scores,
        &term_weights,
        &mut ranks,
        &mut name_scores,
        &mut text_covers,
        &mut expansion,
    );
    apply_cone_boost(
        index,
        &names,
        &pure_name_scores,
        &diagnosed,
        &expansion,
        wants_support,
        failure_task,
        &mut ranks,
    );
    // The rarest task word, by the files that hold it, that a definition's
    // name or the text that promoted it covers. A name the task spells as code
    // and the code a recorded failure points at are what was asked for.
    let covers = |id: usize| {
        let meta = &names[id];
        if meta.is_code || expansion.promoted_from_code_mod.contains(&id) || diagnosed.contains(&id)
        {
            return usize::MAX;
        }
        meta.parts
            .iter()
            .filter_map(|part| term_weights.get(part))
            .chain(text_covers.get(&id))
            .chain(expansion.promoted_covers.get(&id))
            .copied()
            .max()
            .unwrap_or(0)
    };
    // Keep production definitions ahead of tests, scripts, benchmarks and
    // fixtures unless the task asks about them or names them directly.
    let is_support = |id: usize| {
        if wants_support || failure_task || diagnosed.contains(&id) {
            return false;
        }
        !names[id].is_code && is_support_definition(&index.definitions[id])
    };
    let mut ranked: Vec<(bool, usize, usize)> = ranks
        .iter()
        .map(|(&id, &score)| (is_support(id), score, id))
        .collect();
    ranked.sort_by(|&(sup_a, score_a, id_a), &(sup_b, score_b, id_b)| {
        sup_a
            .cmp(&sup_b)
            .then_with(|| score_b.cmp(&score_a))
            .then_with(|| {
                index.definitions[id_a]
                    .location
                    .cmp(&index.definitions[id_b].location)
            })
            .then_with(|| id_a.cmp(&id_b))
    });
    let best_tier = ranked.first().is_some_and(|&(sup, _, _)| sup);
    let best = ranked.first().map_or(0, |&(_, score, _)| score);
    let best_has_name = ranked
        .first()
        .is_some_and(|&(_, _, id)| name_scores.contains_key(&id) || diagnosed.contains(&id));
    let mut queue = VecDeque::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut shown_text: HashSet<usize> = HashSet::new();
    let mut found_exact_code_seed = false;

    // Text leads definitions when it outranks the top definition, or when its
    // file is about a task word rarer than any the top definition covers.
    // On non-doc code tasks, Markdown/prose files never displace matching code
    // definitions; on explicit docs tasks, named doc files lead first.
    let top_covered = ranked.first().map_or(0, |&(_, _, id)| covers(id));
    for &at in &standalone {
        let hit = &passages[at];
        if shown_text.len() >= 5 || report.clipped {
            break;
        }
        let leads_top = if ranked.is_empty() {
            true
        } else if hit.is_doc {
            if !wants_docs {
                false
            } else if hit.exact_file_named {
                true
            } else if top_covered < usize::MAX {
                hit.rank() + hit.focus + 64 > best || hit.focus > top_covered
            } else {
                hit.rank() > best
            }
        } else {
            hit.rank() > best
                || (top_covered < usize::MAX
                    && (hit.rank() + hit.focus > best || hit.focus > top_covered))
        };
        if leads_top && !shown_text.contains(&at) {
            show_text(
                workspace,
                index,
                cache,
                &mut shown_files,
                hit,
                &mut report,
                memory.as_deref_mut(),
            );
            shown_text.insert(at);
        }
    }

    let mut referenced_files: BTreeSet<String> = BTreeSet::new();
    let mut seed_neighbors: HashSet<usize> = HashSet::new();
    let mut seeds_shown = 0usize;
    for (sup, score, id) in ranked {
        if seeds_shown >= 4 || sup != best_tier || score < best / 2 || report.clipped {
            break;
        }
        // When the primary seed is a structural name match, do not let an
        // incidental text-only non-neighbor function steal seed budget ahead of
        // the primary seed's direct callers/callees and cross-language bridges.
        if best_has_name
            && seeds_shown > 0
            && !name_scores.contains_key(&id)
            && !diagnosed.contains(&id)
            && !seed_neighbors.contains(&id)
        {
            continue;
        }
        let def = &index.definitions[id];
        referenced_files.insert(def.location.file.clone());
        report.line(format!(
            "{} [{}] {}{}",
            def.qualified,
            def.kind,
            format_pack_location(def, None),
            if changes.contains(&def.location.file) {
                " [working tree change]"
            } else {
                ""
            }
        ));
        excerpt(
            workspace,
            index,
            cache,
            &mut shown_files,
            &def.location.file,
            def.declaration,
            def.declaration,
            &mut report,
            memory.as_deref_mut(),
        );
        seen.insert(id);
        found_exact_code_seed |=
            names[id].is_code || expansion.promoted_from_code_mod.contains(&id);
        for edge in index.incoming(id) {
            if let Some(from) = edge.from {
                seed_neighbors.insert(from);
            }
        }
        for edge in index.outgoing(id) {
            seed_neighbors.insert(edge.to);
        }
        if def.kind == "trait" && def.location.file.ends_with(".rs") {
            for tm_id in rust_trait_methods(index, id) {
                seed_neighbors.insert(tm_id);
                for edge in index.outgoing(tm_id) {
                    if is_trait_dispatch_edge(index, edge) {
                        seed_neighbors.insert(edge.to);
                    }
                }
                for edge in index.incoming(tm_id) {
                    if is_call(edge.kind)
                        && !is_trait_dispatch_edge(index, edge)
                        && let Some(from) = edge.from
                    {
                        seed_neighbors.insert(from);
                    }
                }
            }
        }
        queue.push_back((id, 0));
        seeds_shown += 1;
    }

    // Plan the BFS dependency cone in memory (capped at 24 symbols / 32 unique
    // links), prioritizing direct structural callers/callees and cross-language
    // bridges ahead of weak imports/references, collapsing duplicate edge labels
    // between the same pair, and hoisting deep `>= 2`-segment shared paths.
    struct PlannedEdgeLabel<'a> {
        kind_label: &'static str,
        inferred: bool,
        file: &'a str,
        spans: BTreeSet<(usize, usize)>,
    }
    struct PlannedLink<'a> {
        other: usize,
        direction: &'static str,
        discovered: bool,
        labels: Vec<PlannedEdgeLabel<'a>>,
    }
    struct PlannedParent<'a> {
        parent_id: usize,
        links: Vec<PlannedLink<'a>>,
    }

    let mut shown_links: BTreeSet<(Option<usize>, usize, Kind)> = BTreeSet::new();
    let mut planned_parents: Vec<PlannedParent<'_>> = Vec::new();
    let mut cone_paths: Vec<&str> = Vec::new();

    while let Some((id, depth)) = queue.pop_front() {
        if depth >= 3 || seen.len() >= 24 {
            continue;
        }
        let parent_def = &index.definitions[id];

        type LabelKey<'a> = (&'static str, bool, &'a str);
        struct NeighborAcc<'a> {
            other: usize,
            direction: &'static str,
            best_key: (bool, usize, Reverse<usize>, &'a Location, usize),
            raw_keys: Vec<(Option<usize>, usize, Kind)>,
            labels: Vec<(LabelKey<'a>, BTreeSet<(usize, usize)>)>,
            label_idx: HashMap<LabelKey<'a>, usize>,
        }

        let mut grouped: Vec<NeighborAcc<'_>> = Vec::new();
        let mut by_neighbor: HashMap<(usize, &'static str), usize> = HashMap::new();

        let mut trait_virtual: Vec<(usize, &Edge, &'static str)> = Vec::new();
        if parent_def.kind == "trait" && parent_def.location.file.ends_with(".rs") {
            for tm_id in rust_trait_methods(index, id) {
                for edge in index.outgoing(tm_id) {
                    if is_trait_dispatch_edge(index, edge) {
                        trait_virtual.push((edge.to, edge, "to"));
                    }
                }
                for edge in index.incoming(tm_id) {
                    if is_call(edge.kind)
                        && !is_trait_dispatch_edge(index, edge)
                        && let Some(from) = edge.from
                        && from != id
                    {
                        trait_virtual.push((from, edge, "from"));
                    }
                }
            }
        }

        let adjacent = index
            .incoming(id)
            .filter_map(|edge| edge.from.map(|from| (from, edge, "from")))
            .chain(index.outgoing(id).map(|edge| (edge.to, edge, "to")))
            .chain(trait_virtual);

        for (other, edge, direction) in adjacent {
            let raw_key = (edge.from, edge.to, edge.kind);
            if shown_links.contains(&raw_key) {
                continue;
            }
            let other_def = &index.definitions[other];
            if crate::lookup::chunks::is_secret_file(&other_def.location.file) {
                continue;
            }
            let support_tier = if wants_support || failure_task {
                !other_def.test
            } else {
                is_support_definition(other_def)
            };
            let edge_tier = cone_edge_tier(index, parent_def, other_def, edge);
            let affinity = ranks.get(&other).copied().unwrap_or(0);
            let sort_key = (
                support_tier,
                edge_tier,
                Reverse(affinity),
                &edge.location,
                other,
            );
            let label_key = (
                edge_relationship(index, edge),
                edge.inferred,
                edge.location.file.as_str(),
            );
            let slot = *by_neighbor.entry((other, direction)).or_insert_with(|| {
                let pos = grouped.len();
                grouped.push(NeighborAcc {
                    other,
                    direction,
                    best_key: sort_key,
                    raw_keys: Vec::new(),
                    labels: Vec::new(),
                    label_idx: HashMap::new(),
                });
                pos
            });
            let acc = &mut grouped[slot];
            if sort_key < acc.best_key {
                acc.best_key = sort_key;
            }
            if !acc.raw_keys.contains(&raw_key) {
                acc.raw_keys.push(raw_key);
            }
            let lslot = *acc.label_idx.entry(label_key).or_insert_with(|| {
                let pos = acc.labels.len();
                acc.labels.push((label_key, BTreeSet::new()));
                pos
            });
            acc.labels[lslot]
                .1
                .insert((edge.location.start, edge.location.end));
        }

        grouped.sort_by(|a, b| a.best_key.cmp(&b.best_key));

        let mut parent_links: Vec<PlannedLink<'_>> = Vec::new();
        for acc in grouped {
            if seen.len() >= 24 || shown_links.len() >= 32 {
                break;
            }
            let mut added_any = false;
            for raw_key in acc.raw_keys {
                if shown_links.len() < 32 && shown_links.insert(raw_key) {
                    added_any = true;
                }
            }
            if !added_any {
                continue;
            }
            let discovered = seen.insert(acc.other);
            let target = &index.definitions[acc.other];
            if !qualified_includes_file(target) {
                cone_paths.push(target.location.file.as_str());
            }
            let labels: Vec<PlannedEdgeLabel<'_>> = acc
                .labels
                .into_iter()
                .map(|((kind_label, inferred, file), spans)| {
                    if file != target.location.file.as_str() {
                        cone_paths.push(file);
                    }
                    PlannedEdgeLabel {
                        kind_label,
                        inferred,
                        file,
                        spans,
                    }
                })
                .collect();
            if discovered {
                queue.push_back((acc.other, depth + 1));
            }
            parent_links.push(PlannedLink {
                other: acc.other,
                direction: acc.direction,
                discovered,
                labels,
            });
        }
        if !parent_links.is_empty() {
            planned_parents.push(PlannedParent {
                parent_id: id,
                links: parent_links,
            });
        }
    }

    let cone_base = hoistable_dir_prefix(&cone_paths, "  base: ");
    if let Some(prefix) = &cone_base
        && !planned_parents.is_empty()
        && !report.clipped
    {
        report.line(format!("  base: {prefix}"));
    }

    for parent in planned_parents {
        if report.clipped {
            break;
        }
        report.line(format!(
            "  {} links:",
            index.definitions[parent.parent_id].qualified
        ));
        if report.clipped {
            break;
        }
        for link in parent.links {
            if report.clipped {
                break;
            }
            let target = &index.definitions[link.other];
            referenced_files.insert(target.location.file.clone());
            for label in &link.labels {
                referenced_files.insert(label.file.to_owned());
            }
            let target_kind = if target.test { "test" } else { &target.kind };
            let target_loc = format_pack_location(target, cone_base.as_deref());
            let format_link_span = |label: &PlannedEdgeLabel<'_>| {
                if label.file == target.location.file {
                    format_same_file_spans(&label.spans)
                } else {
                    format_line_spans_with_base(label.file, &label.spans, cone_base.as_deref())
                }
            };
            if link.labels.len() == 1 {
                let label = &link.labels[0];
                let confidence = if label.inferred { "possible " } else { "" };
                report.line(format!(
                    "    {confidence}{} {} {} [{target_kind}] {target_loc} (link {})",
                    label.kind_label,
                    link.direction,
                    target.qualified,
                    format_link_span(label),
                ));
            } else {
                let parts: Vec<String> = link
                    .labels
                    .iter()
                    .map(|label| {
                        let confidence = if label.inferred { "possible " } else { "" };
                        format!(
                            "{confidence}{} ({})",
                            label.kind_label,
                            format_link_span(label)
                        )
                    })
                    .collect();
                report.line(format!(
                    "    {} {} {} [{target_kind}] {target_loc}",
                    parts.join(", "),
                    link.direction,
                    target.qualified,
                ));
            }
            if link.discovered && !report.clipped {
                excerpt(
                    workspace,
                    index,
                    cache,
                    &mut shown_files,
                    &target.location.file,
                    target.declaration,
                    target.location.end.min(target.declaration + 2),
                    &mut report,
                    memory.as_deref_mut(),
                );
            }
        }
    }

    let mut trailing: Vec<(usize, usize, usize)> = Vec::new();
    for (at, hit) in passages.iter().enumerate() {
        // When the task explicitly named a code identifier that resolved to a
        // symbol in the dependency cone, skip incidental plain-text matches that
        // only hit a split sub-word (e.g. "order" from "purchase_orders").
        if found_exact_code_seed && !hit.matched_explicit {
            continue;
        }
        let file = &hit.location.file;
        if shown_text.contains(&at)
            || (!seen.is_empty()
                && expansion
                    .expanded_decls
                    .contains(&(file.clone(), hit.location.start)))
            || seen.iter().any(|&id| {
                let d = &index.definitions[id];
                d.location.file == *file
                    && (d.declaration..=d.declaration + 2).contains(&hit.location.start)
            })
        {
            continue;
        }
        let in_related = referenced_files.contains(file) || expansion.module_files.contains(file);
        if !wants_docs && !seen.is_empty() && hit.is_narrative_doc {
            continue;
        }
        if !wants_support && !failure_task && !seen.is_empty() && hit.in_support && !in_related {
            continue;
        }
        let path_matches_task = !hit.is_doc
            && (hit.named > 0 || terms(file).iter().any(|part| stems.contains(&stem(part))));
        let (tier, adj_score) = if hit.is_doc && !wants_docs && !seen.is_empty() {
            (3usize, hit.score / 3)
        } else if hit.in_support && !wants_support && !failure_task {
            (2usize, hit.score)
        } else if in_related || path_matches_task {
            (0usize, hit.score)
        } else {
            (1usize, hit.score)
        };
        trailing.push((tier, adj_score, at));
    }
    trailing.sort_by(|&(tier_a, score_a, at_a), &(tier_b, score_b, at_b)| {
        tier_a
            .cmp(&tier_b)
            .then_with(|| score_b.cmp(&score_a))
            .then_with(|| passages[at_a].location.cmp(&passages[at_b].location))
    });
    let mut trailing_docs_shown = 0usize;
    for (_, _, at) in trailing {
        if report.clipped || shown_text.len() >= 5 {
            break;
        }
        let hit = &passages[at];
        if !wants_docs && !seen.is_empty() && hit.is_doc {
            if trailing_docs_shown >= 1 {
                continue;
            }
            trailing_docs_shown += 1;
        }
        show_text(
            workspace,
            index,
            cache,
            &mut shown_files,
            hit,
            &mut report,
            memory.as_deref_mut(),
        );
        shown_text.insert(at);
    }
    referenced_files.extend(shown_files.iter().cloned());
    let inspected: BTreeMap<_, _> = shown_files
        .iter()
        .filter_map(|file| {
            index
                .files
                .get(file)
                .map(|hash| (file.clone(), hash.clone()))
        })
        .collect();
    if !found_run && seen.is_empty() && shown_text.is_empty() {
        report.line("No matching source or recorded failure. Try a symbol, file name, or an error from the log.");
    }
    history::saw_pack(workspace, inspected);
    Ok((report, failure, referenced_files))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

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
        let mut workspace = Workspace::discover(Some(root)).unwrap();
        workspace.origin = workspace.root.clone();
        (dir, workspace)
    }

    #[test]
    fn pack_groups_bfs_links_and_shortens_same_file_locations() {
        let manifest =
            "[package]\nname = \"billing_service\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = "pub mod audit;\npub mod handlers;\n\n\
            pub fn apply_tax(amount: u64) -> u64 {\n    amount + amount / 10\n}\n\n\
            pub fn checkout_total(amount: u64) -> u64 {\n    audit::record_sale(amount);\n    apply_tax(amount)\n}\n\n\
            pub fn bulk_checkout(a: u64, b: u64) -> u64 {\n    checkout_total(a) + checkout_total(b)\n}\n\n\
            pub fn preview_checkout(a: u64) -> u64 {\n    checkout_total(a)\n}\n";
        let handlers = "use crate::checkout_total;\n\n\
            pub fn handle_web(a: u64) -> u64 {\n    checkout_total(a)\n}\n\n\
            pub fn handle_cli(a: u64) -> u64 {\n    checkout_total(a)\n}\n\n\
            pub fn handle_batch(a: u64) -> u64 {\n    checkout_total(a)\n}\n";
        let audit = "pub fn record_sale(amount: u64) -> u64 {\n    amount\n}\n";
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/handlers.rs", handlers),
            ("src/audit.rs", audit),
        ]);
        let index = Index::open(&workspace).unwrap();

        let (report, _) = pack_report(&workspace, &index, "checkout_total", 8000, None).unwrap();
        let out = report.into_string();

        // Parent header appears once (indented so it never acts as a column-0 lead).
        assert_eq!(
            out.matches("  billing_service::checkout_total links:\n")
                .count(),
            1,
            "{out}"
        );
        // Link lines omit the repeated parent qualified prefix.
        let link_lines: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("    ") && line.contains(" (link "))
            .collect();
        assert!(link_lines.len() >= 6, "{out}");
        assert!(
            link_lines
                .iter()
                .all(|line| !line.starts_with("    billing_service::checkout_total ")),
            "{out}"
        );
        // Same-file links (both incoming and same-file outgoing) shorten `(link file:line)` to `(link :line)`.
        assert!(
            out.contains("handle_web [function] src/handlers.rs:3-5 (link :4)\n"),
            "{out}"
        );
        assert!(
            out.contains("apply_tax [function] src/lib.rs:4-6 (link :10)\n"),
            "{out}"
        );
        // Cross-file outgoing link retains its source file path so no location information is lost.
        assert!(
            out.contains("audit::record_sale [function] src/audit.rs:1-3 (link src/lib.rs:9)\n"),
            "{out}"
        );

        // Measure byte savings vs repeating `parent.qualified` + full `(link file:line)` on every link.
        let grouped_link_bytes: usize = out
            .lines()
            .filter(|line| {
                line.ends_with(" links:") || (line.starts_with("    ") && line.contains(" (link "))
            })
            .map(|line| line.len() + 1)
            .sum();
        let mut ungrouped_link_bytes = 0usize;
        let mut current_parent = "";
        for line in out.lines() {
            if let Some(parent) = line
                .strip_prefix("  ")
                .and_then(|s| s.strip_suffix(" links:"))
            {
                current_parent = parent;
            } else if let Some(rest) = line.strip_prefix("    ")
                && rest.contains(" (link ")
            {
                // Reconstruct old format length: `  {parent} {rest_with_full_file}`.
                let extra_file = if rest.contains("(link :") {
                    // Extract file preceding ` (link :` from `{target.location}`.
                    let before = rest.split(" (link :").next().unwrap();
                    let loc = before.rsplit(' ').next().unwrap();
                    loc.rsplit_once(':').map_or(0, |(file, _)| file.len())
                } else {
                    0
                };
                ungrouped_link_bytes += 2 + current_parent.len() + 1 + rest.len() + extra_file + 1;
            }
        }
        assert!(
            grouped_link_bytes < ungrouped_link_bytes,
            "expected byte reduction: grouped={grouped_link_bytes} vs ungrouped={ungrouped_link_bytes}\n{out}"
        );
        // Expect >= 25% savings on link headers/lines for this 6-edge hub.
        assert!(
            grouped_link_bytes * 100 <= ungrouped_link_bytes * 75,
            "expected >=25% link byte savings: grouped={grouped_link_bytes} vs ungrouped={ungrouped_link_bytes}\n{out}"
        );
    }

    #[test]
    fn pack_deduplicates_unchanged_doc_passages_in_session_memory() {
        let doc = "# Deployment Policy\n\
            The canary_rollout_policy requires 5 percent traffic for 30 minutes before expanding to 50 percent.\n\
            Operators verify canary_rollout_policy error budgets and latency histograms in Grafana before promoting.\n\
            Automatic rollback triggers whenever canary_rollout_policy sees error rates above 0.5 percent.\n";
        let short_cfg = "short_toggle = true\n";
        let (_dir, workspace) =
            temp_workspace(&[("docs/rollout.md", doc), ("tiny.toml", short_cfg)]);
        let index = Index::open(&workspace).unwrap();
        let question = "how does canary_rollout_policy work";

        // Baseline without session.
        let plain = pack_report(&workspace, &index, question, 8000, None)
            .unwrap()
            .0
            .into_string();
        assert!(plain.contains("Text docs/rollout.md:"), "{plain}");

        // First call in session prints identically and remembers the passage.
        let mut mem1 = Memory::open(&workspace, Some("sess-doc"), false);
        let first = pack_report(&workspace, &index, question, 8000, mem1.as_mut())
            .unwrap()
            .0
            .into_string();
        mem1.unwrap().save(&workspace);
        assert_eq!(first, plain);

        // Second call in the same session replaces the unchanged passage with a compact pointer.
        let mut mem2 = Memory::open(&workspace, Some("sess-doc"), false);
        let second = pack_report(&workspace, &index, question, 8000, mem2.as_mut())
            .unwrap()
            .0
            .into_string();
        mem2.unwrap().save(&workspace);
        assert!(
            second.contains("Text docs/rollout.md:2,3,4 · unchanged since you read it · "),
            "{second}"
        );
        assert!(
            second.contains("expand docs/rollout.md L2,L3,L4"),
            "{second}"
        );
        assert!(!second.contains("Grafana"), "{second}");
        assert!(
            second.len() * 2 < first.len(),
            "expected >50% reduction on repeated doc pack: second={} vs first={}\n{second}",
            second.len(),
            first.len()
        );

        // `--fresh` reprints the full passage.
        let mut mem_fresh = Memory::open(&workspace, Some("sess-doc"), true);
        let fresh = pack_report(&workspace, &index, question, 8000, mem_fresh.as_mut())
            .unwrap()
            .0
            .into_string();
        mem_fresh.unwrap().save(&workspace);
        assert_eq!(fresh, first);

        // Editing the doc invalidates the seen passage and prints the updated lines.
        let edited = doc.replace("0.5 percent", "0.2 percent");
        fs::write(workspace.root.join("docs/rollout.md"), &edited).unwrap();
        let index_edited = Index::open(&workspace).unwrap();
        let mut mem3 = Memory::open(&workspace, Some("sess-doc"), false);
        let after_edit = pack_report(&workspace, &index_edited, question, 8000, mem3.as_mut())
            .unwrap()
            .0
            .into_string();
        mem3.unwrap().save(&workspace);
        assert!(after_edit.contains("0.2 percent"), "{after_edit}");
        assert!(
            !after_edit.contains("unchanged since you read it"),
            "{after_edit}"
        );

        // Reverting back to the original content prints whole again (not falsely unchanged).
        fs::write(workspace.root.join("docs/rollout.md"), doc).unwrap();
        let index_reverted = Index::open(&workspace).unwrap();
        let mut mem4 = Memory::open(&workspace, Some("sess-doc"), false);
        let after_revert = pack_report(&workspace, &index_reverted, question, 8000, mem4.as_mut())
            .unwrap()
            .0
            .into_string();
        mem4.unwrap().save(&workspace);
        assert!(after_revert.contains("0.5 percent"), "{after_revert}");
        assert!(
            !after_revert.contains("unchanged since you read it"),
            "{after_revert}"
        );

        // A very short 1-line passage stays verbatim rather than inflating with a longer note.
        let short_q = "short_toggle";
        let mut mem_s1 = Memory::open(&workspace, Some("sess-short"), false);
        let short1 = pack_report(&workspace, &index_reverted, short_q, 8000, mem_s1.as_mut())
            .unwrap()
            .0
            .into_string();
        mem_s1.unwrap().save(&workspace);
        let mut mem_s2 = Memory::open(&workspace, Some("sess-short"), false);
        let short2 = pack_report(&workspace, &index_reverted, short_q, 8000, mem_s2.as_mut())
            .unwrap()
            .0
            .into_string();
        mem_s2.unwrap().save(&workspace);
        assert_eq!(short2, short1);
        assert!(
            short2.contains("Text tiny.toml:1 short_toggle = true"),
            "{short2}"
        );
        assert!(!short2.contains("unchanged since you read it"), "{short2}");
    }

    #[test]
    fn pack_excerpts_trim_deep_indentation_and_preserve_line_numbers() {
        let src = concat!(
            "pub mod outer {\n",
            "    pub mod inner {\n",
            "        pub fn compute_tariff_rate(amount: u64) -> u64 {\n",
            "            let base = amount * 2;\n",
            "            base + 10\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"indentdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", src),
        ]);
        let index = Index::open(&workspace).unwrap();
        let out = pack_report(&workspace, &index, "compute_tariff_rate", 8000, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            out.contains("    3 | pub fn compute_tariff_rate(amount: u64) -> u64 {\n"),
            "{out}"
        );
        assert!(
            !out.contains("    3 |         pub fn"),
            "deep leading indent should be trimmed:\n{out}"
        );
    }

    #[test]
    fn pack_caches_file_reads_across_passages_and_multi_symbol_excerpts() {
        let manifest = "[package]\nname = \"cachedemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub fn core_settlement(v: u64) -> u64 {\n    v + 1\n}\n\n",
            "pub fn settle_card(v: u64) -> u64 {\n    core_settlement(v)\n}\n\n",
            "pub fn settle_wire(v: u64) -> u64 {\n    core_settlement(v) + core_settlement(v + 1)\n}\n\n",
            "pub fn settle_batch(v: u64) -> u64 {\n    let a = settle_card(v);\n    settle_wire(a)\n}\n",
        );
        let (_dir, workspace) = temp_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", lib)]);
        let index = Index::open(&workspace).unwrap();

        let mut cache = SourceCache::default();
        let first = pack_report_with_cache(
            &workspace,
            &mut cache,
            &index,
            "core_settlement",
            8000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert_eq!(
            cache.reads(),
            1,
            "multi-symbol pack touching src/lib.rs across passages + 4 excerpts must read disk once"
        );
        let second = pack_report_with_cache(
            &workspace,
            &mut cache,
            &index,
            "core_settlement",
            8000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert_eq!(
            cache.reads(),
            1,
            "second pack on warm cache must do 0 reads"
        );
        assert_eq!(first, second, "cached pack output must stay deterministic");
        assert!(first.contains("core_settlement"), "{first}");
        assert!(first.contains("settle_card"), "{first}");
        assert!(first.contains("settle_wire"), "{first}");
    }

    #[test]
    fn cross_language_dependency_cone_outranks_incidental_text_under_tight_budget() {
        let (_dir, workspace) = temp_workspace(&[
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (\n  order_id INTEGER PRIMARY KEY\n);\n",
            ),
            (
                "backend/orders.py",
                "from fastapi import APIRouter\n\nrouter = APIRouter()\n\n@router.get(\"/api/orders\")\ndef list_orders():\n    return database.execute(\"SELECT order_id FROM purchase_orders\")\n",
            ),
            (
                "frontend/orders.ts",
                "export async function fetchOrders() {\n  const response = await fetch('/api/orders');\n  return response.json();\n}\n",
            ),
            (
                "docs/glossary.md",
                "# Order glossary\n\nEvery order has an order status and order history.\nAn order is created by an order form.\n",
            ),
            (
                "docs/incidental.md",
                "# Release checklist\n\nVerify purchase_orders metrics in dashboard after deploy.\n",
            ),
        ]);
        let index = Index::open(&workspace).unwrap();

        // Tight budget must pack the cross-language SQL + HTTP dependency cone
        // (`purchase_orders` <- `list_orders` <- `fetchOrders`) ahead of
        // incidental plain-text mentions (`docs/incidental.md`).
        let tight = pack_report(&workspace, &index, "purchase_orders", 640, None)
            .unwrap()
            .0
            .into_string();
        assert!(tight.len() <= 640, "len={} > 640\n{tight}", tight.len());
        assert!(
            tight.contains("db/schema.sql::purchase_orders [table] :1-3\n"),
            "polyglot header must drop redundant file repetition:\n{tight}"
        );
        assert!(
            tight.contains("possible SQL relation from backend/orders.py::list_orders [function] :5-7 (link :7)\n"),
            "direct SQL bridge must appear:\n{tight}"
        );
        assert!(
            tight.contains("possible HTTP route from frontend/orders.ts::fetchOrders [function] :1-4 (link :2)\n"),
            "cross-language HTTP bridge must appear before incidental text:\n{tight}"
        );
        assert!(
            !tight.contains("docs/glossary.md"),
            "split sub-token 'order' noise must not displace code cone:\n{tight}"
        );

        // With generous budget, an explicit mention of `purchase_orders` in docs
        // still appears AFTER the dependency cone, while split-only `glossary.md` stays excluded.
        let full = pack_report(&workspace, &index, "purchase_orders", 8000, None)
            .unwrap()
            .0
            .into_string();
        let http_pos = full.find("fetchOrders").unwrap();
        let doc_pos = full.find("docs/incidental.md").unwrap();
        assert!(
            http_pos < doc_pos,
            "cross-language cone must precede incidental text:\n{full}"
        );
        assert!(!full.contains("docs/glossary.md"), "{full}");
    }

    #[test]
    fn pack_expands_file_backed_rust_module_into_backing_symbols() {
        let manifest = "[package]\nname = \"hooksdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = "pub mod agents;\npub mod empty_mod;\npub mod read_gate;\n";
        let read_gate = concat!(
            "pub struct ClientProfile {\n",
            "    pub state_dir: &'static str,\n",
            "}\n\n",
            "pub const CURSOR: ClientProfile = ClientProfile {\n",
            "    state_dir: \"cursor-reads\",\n",
            "};\n\n",
            "pub enum Decision {\n",
            "    Allow,\n",
            "    Deny,\n",
            "}\n\n",
            "/// Evaluates a read and honors exact 1-shot retry bypass.\n",
            "pub fn evaluate_workspace(profile: &ClientProfile) -> Decision {\n",
            "    evaluate_workspace_inner(profile)\n",
            "}\n\n",
            "fn evaluate_workspace_inner(profile: &ClientProfile) -> Decision {\n",
            "    let _ = profile.state_dir;\n",
            "    Decision::Allow\n",
            "}\n\n",
            "pub fn clear_state(dir: &str) {\n",
            "    let _ = dir;\n",
            "}\n\n",
            "fn pad_zero(n: usize) -> usize {\n",
            "    n\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n\n",
            "    #[test]\n",
            "    fn outline_retry_bypass_and_client_state_isolation() {\n",
            "        let _ = evaluate_workspace(&CURSOR);\n",
            "        let _ = pad_zero(1);\n",
            "    }\n",
            "}\n",
        );
        let agents = concat!(
            "use crate::read_gate::{CURSOR, Decision, clear_state, evaluate_workspace};\n\n",
            "pub fn cursor_before_read() -> Decision {\n",
            "    evaluate_workspace(&CURSOR)\n",
            "}\n\n",
            "pub fn cursor_pre_compact() {\n",
            "    clear_state(CURSOR.state_dir);\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/read_gate.rs", read_gate),
            ("src/agents.rs", agents),
            ("src/empty_mod.rs", "// intentionally empty module\n"),
        ]);
        let index = Index::open(&workspace).unwrap();

        let out = pack_report(
            &workspace,
            &index,
            "fix cursor read_gate retry isolation",
            4000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            !out.contains("pub mod read_gate;"),
            "file-backed pub mod stub must not waste a primary slot:\n{out}"
        );
        assert!(
            !out.contains("hooksdemo::read_gate [module]"),
            "file-backed module declaration should expand to backing symbols:\n{out}"
        );
        assert!(
            out.contains("hooksdemo::read_gate::CURSOR [constant] src/read_gate.rs:"),
            "backing module CURSOR symbol must surface:\n{out}"
        );
        assert!(
            out.contains("hooksdemo::read_gate::evaluate_workspace [function] src/read_gate.rs:"),
            "backing module evaluate_workspace symbol must surface:\n{out}"
        );
        assert!(
            out.contains("hooksdemo::agents::cursor_before_read [function] src/agents.rs:"),
            "connected caller cursor_before_read must surface:\n{out}"
        );
        assert!(
            out.contains("outline_retry_bypass_and_client_state_isolation [test]"),
            "directly covering module test must stay visible in links:\n{out}"
        );
        let leads: Vec<&str> = out.lines().filter(|l| !l.starts_with(' ')).collect();
        assert!(
            !leads.iter().any(|l| l.contains("pad_zero")),
            "unrelated private helper must not become a top seed:\n{out}"
        );

        // Bare module name query expands to key externally-used API definitions.
        let bare = pack_report(&workspace, &index, "read_gate", 4000, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            !bare.contains("pub mod read_gate;"),
            "bare module pack must expand instead of emitting pub mod stub:\n{bare}"
        );
        assert!(
            bare.contains("hooksdemo::read_gate::evaluate_workspace")
                && bare.contains("hooksdemo::read_gate::Decision"),
            "bare module pack should surface public API definitions:\n{bare}"
        );

        // Empty file-backed module gracefully retains its declaration instead of disappearing.
        let empty = pack_report(&workspace, &index, "empty_mod", 4000, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            empty.contains("hooksdemo::empty_mod [module] src/lib.rs:"),
            "empty module without backing definitions should fall back to module decl:\n{empty}"
        );
    }

    #[test]
    fn pack_demotes_docs_on_code_tasks_and_surfaces_markdown_on_docs_tasks() {
        let manifest = "[package]\nname = \"docrank\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = "pub mod filters;\npub mod read_gate;\npub mod rollouts;\n";
        let read_gate = concat!(
            "pub const CURSOR: &str = \"cursor-reads\";\n\n",
            "/// Runs read_gate with 1-shot retry isolation.\n",
            "pub fn evaluate_workspace(client: &str) -> bool {\n",
            "    client == CURSOR\n",
            "}\n",
        );
        let rollouts = "pub fn started() -> usize {\n    1\n}\n\npub fn update() -> usize {\n    started()\n}\n";
        let filters = "pub const FILTERS: &[&str] = &[\"cargo\"];\n\npub fn filter_output(name: &str) -> bool {\n    FILTERS.contains(&name)\n}\n";
        let changelog = concat!(
            "# Changelog\n\n",
            "- Multi-client hook parity: shared `read_gate` outline + 1-shot retry isolation wired across Cursor.\n",
        );
        let readme = concat!(
            "# Demo\n\n",
            "## Install\n\n",
            "Run the one-line installer.\n\n",
            "## Features\n\n",
            "| Outlines | Shared `read_gate` cursor retry isolation engine |\n",
        );
        let reference = concat!(
            "# Command Reference\n\n",
            "## Custom Filters\n\n",
            "Configure `[[filters]]` rules in `.justless.toml` and verify them with `justless filters test`.\n",
        );
        let runbook = concat!(
            "# Runbook\n\n",
            "Follow `unique_runbook_procedure` during incident failover.\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/read_gate.rs", read_gate),
            ("src/rollouts.rs", rollouts),
            ("src/filters.rs", filters),
            ("CHANGELOG.md", changelog),
            ("README.md", readme),
            ("docs/reference.md", reference),
            ("docs/runbook.md", runbook),
        ]);
        let index = Index::open(&workspace).unwrap();

        // Code task: CHANGELOG.md and README.md must never crowd out production code.
        let code_pack = pack_report(
            &workspace,
            &index,
            "fix cursor read_gate retry isolation",
            8000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            code_pack.starts_with("docrank::read_gate::"),
            "code task must lead with implementation symbols:\n{code_pack}"
        );
        assert!(
            !code_pack.contains("CHANGELOG.md"),
            "code task must not surface CHANGELOG.md over matching code:\n{code_pack}"
        );
        assert!(
            !code_pack.contains("README.md"),
            "code task must not surface README.md over matching code:\n{code_pack}"
        );

        // Explicit docs task naming README leads with README.md even when body
        // lacks "quick"/"start".
        let readme_pack = pack_report(&workspace, &index, "update README quick start", 4000, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            readme_pack.starts_with("Text README.md:"),
            "explicit README task must rank README.md first:\n{readme_pack}"
        );

        // Explicit docs task naming reference.md leads with docs/reference.md.
        let ref_pack = pack_report(
            &workspace,
            &index,
            "document filters in reference.md",
            4000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            ref_pack.starts_with("Text docs/reference.md:"),
            "explicit reference.md docs task must rank docs/reference.md first:\n{ref_pack}"
        );

        // Explicit CHANGELOG task still surfaces CHANGELOG.md first.
        let cl_pack = pack_report(
            &workspace,
            &index,
            "update CHANGELOG for read_gate release",
            4000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            cl_pack.starts_with("Text CHANGELOG.md:"),
            "explicit CHANGELOG task must rank CHANGELOG.md first:\n{cl_pack}"
        );

        // When no code definitions match a query, docs passages are never hidden.
        let docs_only = pack_report(&workspace, &index, "unique_runbook_procedure", 4000, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            docs_only.starts_with("Text docs/runbook.md:"),
            "doc passage must still surface when no code definitions match:\n{docs_only}"
        );
    }

    #[test]
    fn pack_prefers_dependency_cone_over_unrelated_test_string_matches() {
        let manifest = "[package]\nname = \"conedemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod agents;\n",
            "pub mod billing;\n",
            "pub mod cursor;\n",
            "pub mod find;\n",
            "pub mod read_gate;\n",
            "pub mod unrelated;\n",
        );
        let read_gate = concat!(
            "pub const CURSOR: &str = \"cursor-reads\";\n\n",
            "/// Evaluates read gate with 1-shot retry bypass.\n",
            "pub fn evaluate_workspace(dir: &str) -> bool {\n",
            "    dir == CURSOR\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n\n",
            "    #[test]\n",
            "    fn outline_retry_bypass_and_client_state_isolation() {\n",
            "        assert!(evaluate_workspace(CURSOR));\n",
            "    }\n",
            "}\n",
        );
        let agents = concat!(
            "use crate::read_gate::{CURSOR, evaluate_workspace};\n\n",
            "pub fn cursor_before_read() -> bool {\n",
            "    evaluate_workspace(CURSOR)\n",
            "}\n",
        );
        let find = concat!(
            "pub struct Cursor {\n",
            "    pub line: usize,\n",
            "}\n\n",
            "pub fn next_cursor(c: &Cursor) -> usize {\n",
            "    c.line + 1\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n\n",
            "    #[test]\n",
            "    fn paginates_search_hits() {\n",
            "        let cursor = Cursor { line: 4 };\n",
            "        let hit = (\"services/billing/src/retry.rs\", cursor.line, \"isolation\");\n",
            "        assert_eq!(next_cursor(&cursor), hit.1 + 1);\n",
            "    }\n",
            "}\n",
        );
        let billing = concat!(
            "use crate::cursor::advance_cursor;\n\n",
            "pub fn retry_payment(pos: usize) -> usize {\n",
            "    advance_cursor(pos)\n",
            "}\n",
        );
        let cursor_mod = "pub fn advance_cursor(pos: usize) -> usize {\n    pos + 1\n}\n";
        let unrelated = concat!(
            "pub fn cursor_helper(pos: usize) -> usize {\n",
            "    pos\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn stray_billing_retry_cursor_fixture() {\n",
            "        let _ = \"billing retry cursor fixture\";\n",
            "    }\n",
            "}\n",
        );
        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/read_gate.rs", read_gate),
            ("src/agents.rs", agents),
            ("src/find.rs", find),
            ("src/billing.rs", billing),
            ("src/cursor.rs", cursor_mod),
            ("src/unrelated.rs", unrelated),
        ]);
        let index = Index::open(&workspace).unwrap();

        let gate_pack = pack_report(
            &workspace,
            &index,
            "fix cursor read_gate retry isolation",
            8000,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            gate_pack.contains("conedemo::read_gate::CURSOR")
                && gate_pack.contains("conedemo::read_gate::evaluate_workspace")
                && gate_pack.contains("conedemo::agents::cursor_before_read"),
            "production read_gate + cursor caller cone must surface:\n{gate_pack}"
        );
        assert!(
            gate_pack.contains("outline_retry_bypass_and_client_state_isolation [test]"),
            "directly covering test must still surface:\n{gate_pack}"
        );
        assert!(
            !gate_pack.contains("services/billing/src/retry.rs"),
            "unrelated #[cfg(test)] string match in find.rs must not crowd out production code:\n{gate_pack}"
        );
        assert!(
            !gate_pack.contains("Text src/find.rs:"),
            "unrelated test passage in find.rs must be suppressed when production cone matches:\n{gate_pack}"
        );

        // Multi-term non-module query prefers connected production cone over
        // disconnected same-word helpers and unrelated test strings.
        let cone_pack = pack_report(&workspace, &index, "fix billing retry cursor", 8000, None)
            .unwrap()
            .0
            .into_string();
        let retry_pos = cone_pack
            .find("conedemo::billing::retry_payment [function]")
            .expect("retry_payment must be surfaced");
        let advance_pos = cone_pack
            .find("conedemo::cursor::advance_cursor [function]")
            .expect("connected advance_cursor must be surfaced");
        assert!(
            !cone_pack.contains("stray_billing_retry_cursor_fixture"),
            "unrelated test fixture must not surface:\n{cone_pack}"
        );
        if let Some(helper_pos) = cone_pack.find("conedemo::unrelated::cursor_helper [function]") {
            assert!(
                retry_pos < helper_pos && advance_pos < helper_pos,
                "connected cone must outrank disconnected cursor_helper:\n{cone_pack}"
            );
        }
    }

    #[test]
    fn pack_ranks_idl_and_sql_schemas_and_cross_language_cones_ahead_of_docs() {
        let (_dir, workspace) = temp_workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"idlpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn handle_create_order(req: CreateOrderRequest) -> u64 {\n",
                    "    let _ = req;\n",
                    "    1\n",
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
                    "  string currency = 2;\n",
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
                    "  Money total = 2;\n",
                    "}\n\n",
                    "service OrderService {\n",
                    "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                    "}\n",
                ),
            ),
            (
                "proto/history.proto",
                concat!(
                    "syntax = \"proto3\";\n",
                    "package shop.v1;\n\n",
                    "message OrderHistoryEntry {\n",
                    "  string event = 1;\n",
                    "}\n",
                ),
            ),
            (
                "schema/api.graphql",
                concat!(
                    "type GraphqlOrder {\n",
                    "  id: ID!\n",
                    "  totalCents: Int!\n",
                    "}\n\n",
                    "input CreateOrderInput {\n",
                    "  totalCents: Int!\n",
                    "}\n\n",
                    "type Mutation {\n",
                    "  createOrder(input: CreateOrderInput!): GraphqlOrder!\n",
                    "}\n",
                ),
            ),
            (
                "schema/queries.gql",
                concat!(
                    "type Query {\n",
                    "  findOrder(id: ID!): GraphqlOrder\n",
                    "}\n",
                ),
            ),
            (
                "prisma/schema.prisma",
                concat!(
                    "datasource db {\n",
                    "  provider = \"postgresql\"\n",
                    "}\n\n",
                    "model Order {\n",
                    "  id Int @id\n",
                    "  customerId Int\n",
                    "  customer Customer @relation(fields: [customerId], references: [id])\n",
                    "}\n\n",
                    "model Customer {\n",
                    "  id Int @id\n",
                    "  name String\n",
                    "}\n",
                ),
            ),
            (
                "db/schema.sql",
                concat!(
                    "CREATE TABLE purchase_orders (\n",
                    "  id INTEGER PRIMARY KEY,\n",
                    "  total_cents INTEGER NOT NULL\n",
                    ");\n",
                ),
            ),
            (
                "backend/orders.py",
                concat!(
                    "def list_purchase_orders():\n",
                    "    return db.execute('SELECT id, total_cents FROM purchase_orders')\n",
                ),
            ),
            (
                "src/orders.ts",
                concat!(
                    "import type { Order } from '@prisma/client';\n\n",
                    "export function updateOrderRecord(order: Order): number {\n",
                    "  return order.id;\n",
                    "}\n\n",
                    "export function submitOrderMutation(client: MutationClient, input: CreateOrderInput) {\n",
                    "  return client.createOrder(input);\n",
                    "}\n",
                ),
            ),
            (
                "src/unrelated.ts",
                concat!(
                    "export function updateModelStatus(status: string): string {\n",
                    "  return status;\n",
                    "}\n",
                ),
            ),
            (
                "CHANGELOG.md",
                concat!(
                    "# Changelog\n\n",
                    "- Added currency field to CreateOrderRequest proto, updated prisma Order model, and fixed GraphQL createOrder mutation.\n",
                ),
            ),
            (
                "README.md",
                concat!(
                    "# Shop Schemas\n\n",
                    "Defines CreateOrderRequest proto, prisma Order model, and GraphQL createOrder mutation.\n",
                ),
            ),
            (
                "docs/schemas.md",
                concat!(
                    "# Schema Guide\n\n",
                    "Add currency field to CreateOrderRequest proto.\n",
                    "Update prisma Order model when fields change.\n",
                    "Fix GraphQL createOrder mutation payloads.\n",
                ),
            ),
        ]);
        let index = Index::open(&workspace).unwrap();

        // 1. Protobuf task: leads with CreateOrderRequest, walks imported Money & Rust caller, beats docs.
        let proto_pack = pack_report(
            &workspace,
            &index,
            "add currency field to CreateOrderRequest proto",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            proto_pack.starts_with("proto/orders.proto::CreateOrderRequest [message]"),
            "proto task must lead with CreateOrderRequest message:\n{proto_pack}"
        );
        assert!(
            proto_pack.contains("proto/common.proto::Money [message]"),
            "proto task must walk imported .proto Money message:\n{proto_pack}"
        );
        assert!(
            proto_pack.contains("idlpack::handle_create_order [function]"),
            "proto task must walk cross-language Rust caller:\n{proto_pack}"
        );
        assert!(
            !proto_pack.contains("CHANGELOG.md") && !proto_pack.contains("README.md"),
            "proto task must not surface narrative docs:\n{proto_pack}"
        );
        if let Some(doc_pos) = proto_pack.find("docs/schemas.md") {
            let caller_pos = proto_pack.find("idlpack::handle_create_order").unwrap();
            assert!(
                caller_pos < doc_pos,
                "cross-language code cone must precede Markdown docs:\n{proto_pack}"
            );
        }

        // 2. Prisma task: leads with prisma/schema.prisma::Order, walks TS caller + Customer, beats docs & unrelated TS.
        let prisma_pack = pack_report(&workspace, &index, "update prisma Order model", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            prisma_pack.starts_with("prisma/schema.prisma::Order [model]"),
            "prisma task must lead with Order model:\n{prisma_pack}"
        );
        assert!(
            prisma_pack.contains("src/orders.ts::updateOrderRecord [function]"),
            "prisma task must surface connected TypeScript caller:\n{prisma_pack}"
        );
        assert!(
            prisma_pack.contains("prisma/schema.prisma::Customer [model]"),
            "prisma task must walk related Prisma Customer model:\n{prisma_pack}"
        );
        assert!(
            !prisma_pack.contains("CHANGELOG.md") && !prisma_pack.contains("README.md"),
            "prisma task must not surface narrative docs:\n{prisma_pack}"
        );
        if let Some(unrelated_pos) = prisma_pack.find("updateModelStatus") {
            let caller_pos = prisma_pack.find("updateOrderRecord").unwrap();
            assert!(
                caller_pos < unrelated_pos,
                "connected TS caller must outrank unrelated updateModelStatus:\n{prisma_pack}"
            );
        }

        // 3. GraphQL task: leads with Mutation::createOrder, walks TS caller + input/output types, beats docs.
        let gql_pack = pack_report(
            &workspace,
            &index,
            "fix GraphQL createOrder mutation",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            gql_pack.starts_with("schema/api.graphql::Mutation::createOrder [mutation]"),
            "GraphQL task must lead with Mutation::createOrder:\n{gql_pack}"
        );
        assert!(
            gql_pack.contains("src/orders.ts::submitOrderMutation [function]"),
            "GraphQL task must walk cross-language TS mutation caller:\n{gql_pack}"
        );
        assert!(
            gql_pack.contains("schema/api.graphql::CreateOrderInput [input]")
                && gql_pack.contains("schema/api.graphql::GraphqlOrder [type]"),
            "GraphQL task must walk schema input and return types:\n{gql_pack}"
        );
        assert!(
            !gql_pack.contains("CHANGELOG.md") && !gql_pack.contains("README.md"),
            "GraphQL task must not surface narrative docs:\n{gql_pack}"
        );

        // 4. File-backed schema query (`update prisma schema`) expands into concrete models
        //    instead of stopping at a bare `[file]` header (`datasource db`).
        let file_pack = pack_report(&workspace, &index, "update prisma schema", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            file_pack.starts_with("prisma/schema.prisma::Order [model]"),
            "file-backed prisma schema query must expand to Order model:\n{file_pack}"
        );
        assert!(
            !file_pack.contains("prisma/schema.prisma [file]"),
            "expanded schema file wrapper must not waste a seed slot:\n{file_pack}"
        );
        assert!(
            file_pack.contains("src/orders.ts::updateOrderRecord"),
            "expanded schema model must still walk cross-language TS caller:\n{file_pack}"
        );

        let sql_pack = pack_report(
            &workspace,
            &index,
            "add currency column to purchase_orders sql table",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            sql_pack.starts_with("db/schema.sql::purchase_orders [table]"),
            "SQL table task must lead with purchase_orders table:\n{sql_pack}"
        );
        assert!(
            sql_pack.contains("backend/orders.py::list_purchase_orders [function]"),
            "SQL table task must walk cross-language Python caller:\n{sql_pack}"
        );
        assert!(
            !sql_pack.contains("CHANGELOG.md") && !sql_pack.contains("README.md"),
            "SQL task must not surface narrative docs:\n{sql_pack}"
        );

        // 5. `.gql` extension matches `graphql` alias, and `history.proto` is never demoted as a doc.
        let gql_ext_pack = pack_report(
            &workspace,
            &index,
            "fix graphql findOrder query",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            gql_ext_pack.starts_with("schema/queries.gql::Query::findOrder [query]"),
            ".gql query must lead with Query::findOrder:\n{gql_ext_pack}"
        );

        assert!(!is_doc_file("proto/history.proto"));
        assert!(!is_changelog_or_readme("proto/history.proto"));
        let hist_pack = pack_report(
            &workspace,
            &index,
            "inspect protobuf OrderHistoryEntry",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            hist_pack.starts_with("proto/history.proto::OrderHistoryEntry [message]"),
            "proto/history.proto must rank as first-class schema code:\n{hist_pack}"
        );

        // 6. Disambiguation: when same-named code symbols exist alongside IDL schemas,
        //    schema language + kind terms decisively rank the schema symbol first.
        let (_dir2, ws2) = temp_workspace(&[
            (
                "app/dto.ts",
                concat!(
                    "export interface Order {\n",
                    "  id: number;\n",
                    "}\n\n",
                    "export function createOrder(total: number): Order {\n",
                    "  return { id: total };\n",
                    "}\n",
                ),
            ),
            ("prisma/schema.prisma", "model Order {\n  id Int @id\n}\n"),
            (
                "schema/api.graphql",
                "type Mutation {\n  createOrder(total: Int!): String!\n}\n",
            ),
        ]);
        let idx2 = Index::open(&ws2).unwrap();
        let disambig_prisma = pack_report(&ws2, &idx2, "update prisma Order model", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            disambig_prisma.starts_with("prisma/schema.prisma::Order [model]"),
            "prisma Order model query must beat app/dto.ts::Order interface:\n{disambig_prisma}"
        );
        let disambig_gql = pack_report(&ws2, &idx2, "fix GraphQL createOrder mutation", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            disambig_gql.starts_with("schema/api.graphql::Mutation::createOrder [mutation]"),
            "GraphQL createOrder mutation query must beat app/dto.ts::createOrder:\n{disambig_gql}"
        );
    }

    #[test]
    fn pack_openapi_and_swagger_tasks_surface_spec_handler_and_caller_ahead_of_docs() {
        if !Grammar::Python.is_available() || !Grammar::TypeScript.is_available() {
            return;
        }
        let (_dir, workspace) = temp_workspace(&[
            (
                "docs/openapi.md",
                concat!(
                    "# OpenAPI Orders Endpoint\n\n",
                    "The openapi orders endpoint returns an Order payload.\n",
                    "Swagger orders endpoint documentation.\n",
                ),
            ),
            (
                "README.md",
                "# Orders Service\n\nUses openapi orders endpoint and swagger.\n",
            ),
            (
                "api/openapi.yaml",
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
                "web/orders.ts",
                concat!(
                    "export async function fetchOrder(id: string) {\n",
                    "  return fetch(`/api/v1/orders/${id}`);\n",
                    "}\n",
                ),
            ),
        ]);
        let index = Index::open(&workspace).unwrap();

        let pack_out = pack_report(&workspace, &index, "openapi orders endpoint", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            pack_out.starts_with("api/openapi.yaml::getOrder [endpoint]"),
            "openapi orders endpoint pack must lead with OpenAPI spec endpoint:\n{pack_out}"
        );
        assert!(
            pack_out.contains("backend/orders.py::get_order_handler"),
            "pack must surface backend handler:\n{pack_out}"
        );
        assert!(
            pack_out.contains("web/orders.ts::fetchOrder"),
            "pack must surface frontend caller:\n{pack_out}"
        );
        if let Some(doc_pos) = pack_out.find("docs/openapi.md") {
            let spec_pos = pack_out.find("api/openapi.yaml::getOrder").unwrap();
            let handler_pos = pack_out
                .find("backend/orders.py::get_order_handler")
                .unwrap();
            let caller_pos = pack_out.find("web/orders.ts::fetchOrder").unwrap();
            assert!(
                spec_pos < doc_pos && handler_pos < doc_pos && caller_pos < doc_pos,
                "spec, handler, and caller must all rank ahead of docs:\n{pack_out}"
            );
        }

        // Swagger 2.0 JSON affinity + file expansion also ranks ahead of docs.
        let (_dir2, ws2) = temp_workspace(&[
            (
                "docs/swagger.md",
                "# Swagger Invoices Endpoint\nDescribes swagger invoices endpoint.\n",
            ),
            (
                "api/swagger.json",
                r##"{
  "swagger": "2.0",
  "basePath": "/api/v2",
  "paths": {
    "/invoices/{id}": {
      "get": {
        "operationId": "getInvoice",
        "responses": {
          "200": { "schema": { "$ref": "#/definitions/Invoice" } }
        }
      }
    }
  },
  "definitions": {
    "Invoice": { "type": "object" }
  }
}
"##,
            ),
            (
                "web/invoices.ts",
                concat!(
                    "export async function fetchInvoice(id: string) {\n",
                    "  return fetch(`/api/v2/invoices/${id}`);\n",
                    "}\n",
                ),
            ),
        ]);
        let idx2 = Index::open(&ws2).unwrap();
        let swagger_pack = pack_report(&ws2, &idx2, "swagger invoices endpoint", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            swagger_pack.starts_with("api/swagger.json::getInvoice [endpoint]"),
            "swagger invoices endpoint must lead with Swagger spec endpoint:\n{swagger_pack}"
        );
        assert!(
            swagger_pack.contains("web/invoices.ts::fetchInvoice"),
            "swagger pack must surface frontend caller:\n{swagger_pack}"
        );
    }

    #[test]
    fn pack_rust_trait_query_pulls_trait_and_concrete_implementations_ahead_of_docs() {
        let manifest = "[package]\nname = \"traitpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = "pub mod scanner;\npub mod workers;\npub mod callers;\n";
        let scanner = concat!(
            "pub trait Scanner {\n",
            "    fn scan(&self) -> u32;\n",
            "}\n",
        );
        let workers = concat!(
            "use crate::scanner::Scanner;\n\n",
            "pub struct Worker;\n\n",
            "impl Worker {\n",
            "    fn scan_detail(&self) -> u32 {\n",
            "        42\n",
            "    }\n",
            "}\n\n",
            "impl Scanner for Worker {\n",
            "    fn scan(&self) -> u32 {\n",
            "        self.scan_detail()\n",
            "    }\n",
            "}\n\n",
            "pub struct FastWorker;\n\n",
            "impl Scanner for FastWorker {\n",
            "    fn scan(&self) -> u32 {\n",
            "        99\n",
            "    }\n",
            "}\n",
        );
        let callers = concat!(
            "use crate::scanner::Scanner;\n\n",
            "pub fn run_all(s: &dyn Scanner) -> u32 {\n",
            "    s.scan()\n",
            "}\n",
        );
        let docs = concat!(
            "# Scanner trait implementations\n\n",
            "Scanner trait implementations are documented here for operators.\n",
            "Scanner trait implementations include Worker and FastWorker.\n",
        );
        let changelog = concat!(
            "# Changelog\n\n",
            "- Added Scanner trait implementations support.\n",
        );

        let (_dir, workspace) = temp_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/scanner.rs", scanner),
            ("src/workers.rs", workers),
            ("src/callers.rs", callers),
            ("docs/scanner.md", docs),
            ("CHANGELOG.md", changelog),
        ]);
        let index = Index::open(&workspace).unwrap();

        // 1. Trait query leads with `Scanner` trait and pulls concrete implementations
        //    (`Worker::scan`, `FastWorker::scan`), their helpers, and callers ahead of docs.
        let out = pack_report(
            &workspace,
            &index,
            "Scanner trait implementations",
            4096,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(
            out.starts_with("traitpack::scanner::Scanner [trait] src/scanner.rs:1-3\n"),
            "trait query must lead with the trait definition:\n{out}"
        );
        assert!(
            out.contains("possible dispatch to traitpack::workers::Worker::scan [method]"),
            "pack must pull Worker::scan into dependency cone:\n{out}"
        );
        assert!(
            out.contains("possible dispatch to traitpack::workers::FastWorker::scan [method]"),
            "pack must pull FastWorker::scan into dependency cone:\n{out}"
        );
        assert!(
            out.contains("traitpack::workers::Worker::scan_detail [method]"),
            "pack must expand concrete implementor helper callee:\n{out}"
        );
        assert!(
            out.contains("traitpack::callers::run_all [function]"),
            "pack must surface `&dyn Scanner` caller:\n{out}"
        );
        assert!(
            !out.contains("CHANGELOG.md"),
            "CHANGELOG must not displace trait code pack:\n{out}"
        );
        if let Some(doc_pos) = out.find("docs/scanner.md") {
            let worker_pos = out.find("Worker::scan").unwrap();
            let fast_pos = out.find("FastWorker::scan").unwrap();
            let caller_pos = out.find("run_all").unwrap();
            assert!(
                worker_pos < doc_pos && fast_pos < doc_pos && caller_pos < doc_pos,
                "trait implementations and callers must rank ahead of docs:\n{out}"
            );
        }

        // 2. Tight budget still packs the trait and concrete implementation cleanly without docs.
        let tight = pack_report(
            &workspace,
            &index,
            "Scanner trait implementations",
            650,
            None,
        )
        .unwrap()
        .0
        .into_string();
        assert!(tight.len() <= 650, "len={} > 650\n{tight}", tight.len());
        assert!(
            tight.contains("traitpack::scanner::Scanner [trait]") && tight.contains("Worker::scan"),
            "tight budget must retain trait + concrete implementation:\n{tight}"
        );
        assert!(!tight.contains("docs/scanner.md"), "{tight}");
        assert!(!tight.contains("CHANGELOG.md"), "{tight}");

        // 3. Querying a concrete trait-impl method pulls its parent trait method and `&dyn` caller.
        let impl_pack = pack_report(&workspace, &index, "Worker::scan", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            impl_pack.starts_with("traitpack::workers::Worker::scan [method]"),
            "{impl_pack}"
        );
        assert!(
            impl_pack.contains("possible dispatch from traitpack::scanner::Scanner::scan"),
            "{impl_pack}"
        );
        assert!(
            impl_pack.contains("traitpack::callers::run_all"),
            "{impl_pack}"
        );
    }

    #[test]
    fn pack_nextjs_sveltekit_routes_and_orm_repositories_surface_sql_and_openapi() {
        use tempfile::TempDir;

        if !Grammar::TypeScript.is_available() || !Grammar::Sql.is_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write(
            "db/schema.sql",
            "CREATE TABLE purchase_orders (\n  id INT PRIMARY KEY,\n  total INT NOT NULL\n);\n",
        );
        write(
            "spec/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "paths:\n",
                "  /api/orders/{id}:\n",
                "    get:\n",
                "      operationId: getPurchaseOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        );
        write(
            "src/repo/orders.ts",
            concat!(
                "export function fetchPurchaseOrderRow(db: any, id: string) {\n",
                "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                "}\n",
            ),
        );
        write(
            "src/app/api/orders/[id]/route.ts",
            concat!(
                "import { fetchPurchaseOrderRow } from '../../../../repo/orders';\n",
                "export async function GET(req: Request) {\n",
                "  return Response.json(fetchPurchaseOrderRow(null, '1'));\n",
                "}\n",
            ),
        );
        write(
            "src/web/orders.ts",
            concat!(
                "export function loadPurchaseOrder() {\n",
                "  return fetch('/api/orders/42');\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let workspace = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&workspace).unwrap();

        // 1. Packing the ORM repository surfaces the underlying SQL table schema & excerpt.
        let orm_pack = pack_report(&workspace, &index, "fetchPurchaseOrderRow", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            orm_pack.starts_with("src/repo/orders.ts::fetchPurchaseOrderRow [function]"),
            "{orm_pack}"
        );
        assert!(
            orm_pack.contains("possible SQL relation to db/schema.sql::purchase_orders [table]")
                && orm_pack.contains("CREATE TABLE purchase_orders"),
            "packing ORM repository must surface SQL table schema:\n{orm_pack}"
        );
        assert!(
            orm_pack.contains("src/app/api/orders/[id]/route.ts::GET [function]"),
            "packing ORM repository must surface Next.js route caller:\n{orm_pack}"
        );

        // 2. Packing the OpenAPI endpoint surfaces Next.js GET + frontend caller + ORM/SQL!
        let oa_pack = pack_report(&workspace, &index, "getPurchaseOrder", 4096, None)
            .unwrap()
            .0
            .into_string();
        assert!(
            oa_pack.contains("src/app/api/orders/[id]/route.ts::GET [function]")
                && oa_pack.contains("src/web/orders.ts::loadPurchaseOrder [function]"),
            "packing OpenAPI endpoint must surface Next.js handler and frontend caller:\n{oa_pack}"
        );
    }

    #[test]
    fn pack_refuses_tfvars_kubeconfig_k8s_secret_and_pem_key_lines() {
        let dir = tempfile::TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };

        let tfvars_val = ["TfvarsPack", "Canary91x"].concat();
        let k8s_val = ["K8sPack", "Canary92x"].concat();
        let kube_val = ["KubePack", "Canary93x"].concat();
        let pem_hdr = ["-----BEGIN ", "RSA PRIVATE KEY-----"].concat();
        let pem_ftr = ["-----END ", "RSA PRIVATE KEY-----"].concat();
        let pem_body = [
            "MIIEowIBAA",
            "KCAQEA7V5k9p3m2n8q4r6s1t0u2v3w4x5y6z7a8b9c0d1e2f3g4h5i",
        ]
        .concat();

        write(
            "infra/prod.tfvars",
            &format!("db_pass{} = \"{tfvars_val}\"\n", "word"),
        );
        write("kubeconfig", &format!("tok{}en: {kube_val}\n", ""));
        write(
            "k8s/db-secret.yaml",
            &format!(
                "apiVersion: v1\nkind: Secret\nmetadata:\n  name: db-creds\ndata:\n  DB_PASS: {k8s_val}\n"
            ),
        );
        // Non-secret filename containing a K8s Secret document.
        write(
            "k8s/manifest.yaml",
            &format!(
                concat!(
                    "apiVersion: v1\n",
                    "kind: Secret\n",
                    "metadata:\n",
                    "  name: manifest-creds\n",
                    "data:\n",
                    "  DB_PASS: {val}\n",
                ),
                val = k8s_val
            ),
        );
        write(
            "notes.txt",
            &format!(
                "Deployment notes for db_password rotation.\n{pem_hdr}\n{pem_body}\n{pem_ftr}\n"
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let workspace = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&workspace).unwrap();

        for query in [
            "prod.tfvars db_password",
            tfvars_val.as_str(),
            "kubeconfig token",
            "db-secret manifest-creds DB_PASS",
            k8s_val.as_str(),
            "Deployment notes db_password rotation",
        ] {
            let out = pack_report(&workspace, &index, query, 4096, None)
                .unwrap()
                .0
                .into_string();
            for forbidden in [
                "prod.tfvars",
                "kubeconfig",
                "db-secret.yaml",
                tfvars_val.as_str(),
                k8s_val.as_str(),
                kube_val.as_str(),
                pem_body.as_str(),
            ] {
                assert!(
                    !out.contains(forbidden),
                    "pack for `{query}` leaked `{forbidden}`:\n{out}"
                );
            }
        }
    }
}
