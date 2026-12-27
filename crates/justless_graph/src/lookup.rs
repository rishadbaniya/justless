//! `justless lookup QUESTION`: the few symbols, Markdown sections and
//! configuration blocks most likely to answer a question about the repository.
//!
//! Each file is split along the symbols the index's parsers find, Markdown
//! headings, `[section]` headers and fixed windows. Chunks are ranked by a
//! field-weighted relevance score over identifier-aware words, where a match
//! in a name counts more than one in a signature, doc comment or body.

pub(crate) mod chunks;
mod graph;
mod logs;
mod score;
mod segment;
mod snippet;
mod store;
mod tokens;

pub use segment::LOOKUP_VERSION;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{self, Write};

use anyhow::{Result, anyhow};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Value, json};

use crate::context::{is_trait_dispatch_edge, parent_rust_trait, rust_trait_methods};
use crate::index::{Index, is_call};
use crate::map;
use chunks::Class;
use justless_core::workspace::{Invocation, Location, Workspace};
use justless_state::capture::{self, Stream};
use justless_syntax::idl_graph::IdlLanguage;
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::{HttpMethod, Kind, normalize_route_template};
use score::{Part, Picked, Scores};
use tokens::Question;

const MARKER: &str = "[context budget reached]\n";
const EXCERPT_LINES: usize = 40;
/// The most log windows `--logs` adds.
const LOG_RESULTS: usize = 3;
const MAX_WORDS: usize = 120;

pub fn command() -> Command<'static> {
    Command::new("lookup")
        .about("Rank the code, docs and config that best answer a question")
        .arg(
            Arg::new("question")
                .required(true)
                .multiple_values(true)
                .value_name("QUESTION"),
        )
        .arg(justless_core::cli_args::number(
            "limit",
            "8",
            "Maximum results",
        ))
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print structured results"),
        )
        .arg(
            Arg::new("logs")
                .long("logs")
                .help("Also rank output captured by justless run"),
        )
        .arg(
            Arg::new("graph")
                .long("graph")
                .help("Trace shortest code-graph paths connecting ranked symbols"),
        )
        .arg(justless_core::cli_args::budget())
}

/// Where a result came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Code,
    Doc,
    Text,
    Data,
    Log,
}

impl Source {
    fn from_class(class: Class) -> Self {
        match class {
            Class::Code => Self::Code,
            Class::Doc => Self::Doc,
            Class::Text => Self::Text,
            Class::Data => Self::Data,
            Class::Log => Self::Log,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Code => Class::Code.source(),
            Self::Doc => Class::Doc.source(),
            Self::Text => Class::Text.source(),
            Self::Data => Class::Data.source(),
            Self::Log => Class::Log.source(),
        }
    }
}

pub struct Options {
    pub limit: usize,
    pub logs: bool,
}

/// One ranked place. For a log result, `location.file` is the run ID and
/// `run` names the run and stream.
#[derive(Clone)]
pub struct Hit {
    pub source: Source,
    pub location: Location,
    pub run: Option<(String, Stream)>,
    /// The exit status of a log result's run.
    pub status: Option<i32>,
    pub kind: String,
    pub name: String,
    pub score: f64,
    /// Up to two best-matching lines, in line order.
    pub lines: Vec<(usize, String)>,
    /// The size of the whole result in bytes, when its file could be read.
    pub bytes: Option<usize>,
    /// Other files with the same lines, because their contents are identical.
    pub same: Vec<String>,
}

pub struct Ranking {
    pub hits: Vec<Hit>,
    /// Live chunks with a score above zero.
    pub total: usize,
    pub matched: Vec<String>,
    pub unmatched: Vec<String>,
    /// The question had more terms than are used.
    pub truncated: bool,
    /// How the printed commands start, so they reach this workspace.
    pub justless: Invocation,
    /// With `--logs`, the matching log windows per stream.
    pub logs: Option<capture::Tally>,
}

const SOURCE: usize = 0;
const LOGS: usize = 1;

#[derive(Clone, Copy)]
struct Candidate {
    /// [`SOURCE`] or [`LOGS`].
    group: usize,
    part: usize,
    chunk: u32,
    score: f64,
}

struct RankedLookup {
    ranking: Ranking,
    index: Option<Index>,
    overlay: Option<graph::GraphOverlay>,
    route_handlers: Vec<usize>,
    graph_seeds: Vec<Hit>,
}

/// Ranks chunks for `question`, refreshing the lookup store first.
pub fn rank(workspace: &Workspace, question: &str, options: &Options) -> Result<Ranking> {
    Ok(rank_with_routes_and_seeds(workspace, question, options, false)?.ranking)
}

#[cfg(test)]
fn rank_with_routes(
    workspace: &Workspace,
    raw_question: &str,
    options: &Options,
) -> Result<(Ranking, Option<Index>, Vec<usize>)> {
    let ranked = rank_with_routes_and_seeds(workspace, raw_question, options, false)?;
    Ok((ranked.ranking, ranked.index, ranked.route_handlers))
}

fn rank_with_routes_and_seeds(
    workspace: &Workspace,
    raw_question: &str,
    options: &Options,
    need_graph_seeds: bool,
) -> Result<RankedLookup> {
    let question =
        Question::parse(raw_question).ok_or_else(|| anyhow!("enter a question or keywords"))?;
    let loaded = store::load(workspace, options.logs)?;
    // Postings are read only while scoring, so damage there shows up here.
    let (mut ranking, graph_seeds) =
        match rank_in(workspace, &loaded, &question, options, need_graph_seeds) {
            Err(error) if segment::is_corrupt(&error) => {
                drop(loaded);
                eprintln!("lookup index was damaged and has been rebuilt");
                let loaded = store::rebuild(workspace, options.logs)?;
                rank_in(workspace, &loaded, &question, options, need_graph_seeds)?
            }
            result => result?,
        };
    let Some(route_query) = parse_route_query(raw_question) else {
        return Ok(RankedLookup {
            ranking,
            index: None,
            overlay: None,
            route_handlers: Vec::new(),
            graph_seeds,
        });
    };
    let Ok(index) = Index::open(workspace) else {
        return Ok(RankedLookup {
            ranking,
            index: None,
            overlay: None,
            route_handlers: Vec::new(),
            graph_seeds,
        });
    };
    let overlay = graph::GraphOverlay::build(workspace, &index);
    let route_handlers = apply_route_boost(
        workspace,
        &index,
        &overlay,
        &route_query,
        &question,
        options.limit,
        &mut ranking,
    );
    Ok(RankedLookup {
        ranking,
        index: Some(index),
        overlay: Some(overlay),
        route_handlers,
        graph_seeds,
    })
}

/// Parsed HTTP endpoint intent from a lookup query such as `"POST /api/orders"`,
/// `"/api/orders/:id"`, `"/api/orders/123"`, or `"orders endpoint"`.
struct RouteQuery {
    method: Option<HttpMethod>,
    /// Soft HTTP method inferred from a single CRUD verb in a keyword-style
    /// route query (e.g. `"create order endpoint"` -> `POST`).
    inferred_method: Option<HttpMethod>,
    /// Normalized template from an explicit `/...` path in the query.
    template: Option<String>,
    /// Non-empty `/`-separated segments of `template`.
    segments: Vec<String>,
    /// Stemmed concept terms (excluding stopwords and route noise words).
    concept_terms: Vec<String>,
    /// Compact identifier forms of concept words (CamelCase/snake_case agnostic).
    compact_terms: Vec<String>,
}

const ROUTE_NOISE: &[&str] = &[
    "endpoint",
    "endpoints",
    "route",
    "routes",
    "handler",
    "handlers",
    "http",
    "rest",
    "url",
    "uri",
    "path",
    "request",
    "method",
];

const SOURCE_FILE_EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "go", "java", "kt",
    "kts", "cs", "rb", "php", "swift", "scala", "sql", "md", "markdown", "mdx", "toml", "yaml",
    "yml", "jsonc", "json5", "txt", "ini", "cfg", "conf", "c", "h", "hh", "cpp", "cc", "cxx",
    "hpp", "hxx", "sh", "bash", "zsh", "html", "css", "scss", "vue", "svelte", "astro", "zig",
    "lua", "ex", "exs", "dart", "hcl", "tf", "tofu", "tfvars", "nix", "ps1", "psm1", "groovy",
    "gradle", "jl", "bzl", "bazel", "cmake", "mk", "proto", "graphql", "gql", "prisma", "lock",
];

const OS_ROOT_PREFIXES: &[&str] = &[
    "/Users/",
    "/home/",
    "/tmp/",
    "/var/",
    "/etc/",
    "/opt/",
    "/usr/",
    "/private/",
];

fn strip_url_origin(token: &str) -> &str {
    for scheme in ["http://", "https://"] {
        if token.len() > scheme.len() && token[..scheme.len()].eq_ignore_ascii_case(scheme) {
            let after = &token[scheme.len()..];
            if let Some(slash) = after.find('/') {
                return &after[slash..];
            }
        }
    }
    token
}

fn looks_like_route_path(token: &str, preceded_by_method: bool) -> bool {
    if !token.starts_with('/') || token.starts_with("//") || token.len() < 2 {
        return false;
    }
    if !preceded_by_method {
        if OS_ROOT_PREFIXES
            .iter()
            .any(|prefix| token.starts_with(prefix))
        {
            return false;
        }
        let path_only = token.split(['?', '#']).next().unwrap_or(token);
        if let Some(last) = path_only.rsplit('/').next()
            && let Some((_, ext)) = last.rsplit_once('.')
            && SOURCE_FILE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        {
            return false;
        }
    }
    true
}

fn parse_route_query(question: &str) -> Option<RouteQuery> {
    let raw_pieces: Vec<&str> = question
        .split_whitespace()
        .map(|piece| {
            piece.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';' | '?' | '!'
                )
            })
        })
        .filter(|piece| !piece.is_empty())
        .collect();
    if raw_pieces.is_empty() {
        return None;
    }

    let mut method: Option<HttpMethod> = None;
    let mut template: Option<String> = None;
    let mut has_route_keyword = false;

    for (idx, &piece) in raw_pieces.iter().enumerate() {
        let lower_clean = piece.trim_end_matches('.');
        if matches!(
            lower_clean.to_ascii_lowercase().as_str(),
            "endpoint" | "endpoints" | "route" | "routes"
        ) {
            has_route_keyword = true;
        }
        let candidate_path = strip_url_origin(piece);
        let prev_method = idx
            .checked_sub(1)
            .and_then(|prev| HttpMethod::parse(raw_pieces[prev]));
        if template.is_none()
            && looks_like_route_path(candidate_path, prev_method.is_some())
            && let Some(norm) = normalize_route_template(candidate_path)
        {
            template = Some(norm);
            if let Some(m) = prev_method {
                method = Some(m);
            }
        }
    }

    if method.is_none() {
        for &piece in &raw_pieces {
            if let Some(parsed) = HttpMethod::parse(piece) {
                let all_upper = piece.bytes().all(|b| b.is_ascii_uppercase());
                if all_upper || template.is_some() || has_route_keyword {
                    method = Some(parsed);
                    break;
                }
            }
        }
    }

    let mut concept_terms = Vec::new();
    let mut compact_terms = Vec::new();
    let mut tokenizer = tokens::Tokenizer::default();
    let method_word = method.map(|m| m.as_str().to_ascii_lowercase());
    tokens::words(question, |_, word| {
        let lower = word.to_ascii_lowercase();
        if tokens::STOPWORDS.contains(&lower.as_str())
            || ROUTE_NOISE.contains(&lower.as_str())
            || method_word.as_deref() == Some(lower.as_str())
        {
            return;
        }
        let compact = tokens::compact_ident(word);
        if compact.len() >= 2 && !compact_terms.contains(&compact) {
            compact_terms.push(compact);
        }
        tokenizer.word(word, |token| {
            if !concept_terms.iter().any(|seen| seen == token) {
                concept_terms.push(token.to_owned());
            }
        });
    });

    if template.is_none() && !(has_route_keyword && (!concept_terms.is_empty() || method.is_some()))
    {
        return None;
    }

    // For keyword-style route queries without an explicit HTTP method
    // (e.g. `"create order endpoint"`), infer a soft method hint only when a
    // single unambiguous CRUD verb family appears in the query.
    let inferred_method = if method.is_none() && has_route_keyword {
        let mut hinted: Option<HttpMethod> = None;
        let mut ambiguous = false;
        for &piece in &raw_pieces {
            let lower = piece.trim_end_matches('.').to_ascii_lowercase();
            let candidate = match lower.as_str() {
                "create" | "creates" | "creating" | "add" | "submit" | "insert" => {
                    Some(HttpMethod::Post)
                }
                "get" | "list" | "fetch" | "read" | "show" | "find" => Some(HttpMethod::Get),
                "update" | "edit" | "modify" | "replace" => Some(HttpMethod::Put),
                "delete" | "remove" | "destroy" => Some(HttpMethod::Delete),
                _ => None,
            };
            if let Some(m) = candidate {
                if let Some(prev) = hinted
                    && prev != m
                {
                    ambiguous = true;
                    break;
                }
                hinted = Some(m);
            }
        }
        (!ambiguous).then_some(hinted).flatten()
    } else {
        None
    };

    let segments = template
        .as_deref()
        .map(|path| {
            path.split('/')
                .filter(|seg| !seg.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(RouteQuery {
        method,
        inferred_method,
        template,
        segments,
        concept_terms,
        compact_terms,
    })
}

fn looks_like_param_value(seg: &str) -> bool {
    if seg == ":param" {
        return true;
    }
    let has_digit = seg.bytes().any(|b| b.is_ascii_digit());
    let is_uuid = seg.len() >= 32
        && seg
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'_');
    has_digit || is_uuid || seg.eq_ignore_ascii_case("id")
}

fn segment_matches(query_seg: &str, route_seg: &str) -> Option<f64> {
    if route_seg == ":param" {
        if query_seg == ":param" {
            return Some(1.0);
        }
        return Some(if looks_like_param_value(query_seg) {
            0.95
        } else {
            0.75
        });
    }
    if query_seg == ":param" {
        return None;
    }
    if query_seg.eq_ignore_ascii_case(route_seg) {
        return Some(1.0);
    }
    let qc = tokens::compact_ident(query_seg);
    let rc = tokens::compact_ident(route_seg);
    if !qc.is_empty() && qc == rc {
        return Some(0.95);
    }
    None
}

fn is_generic_route_segment(seg: &str) -> bool {
    seg == ":param"
        || seg.eq_ignore_ascii_case("api")
        || (seg.len() <= 3
            && (seg.starts_with('v') || seg.starts_with('V'))
            && seg[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn score_route_match(query: &RouteQuery, route_template: &str, handler_name: &str) -> f64 {
    let route_segs: Vec<&str> = route_template
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();

    if let Some(q_tmpl) = query.template.as_deref() {
        if q_tmpl.eq_ignore_ascii_case(route_template) {
            return 5.0;
        }
        let q_segs = &query.segments;
        if q_segs.is_empty() || route_segs.is_empty() {
            return 0.0;
        }
        if q_segs.len() == route_segs.len() {
            let mut literal_matches = 0usize;
            let mut sum = 0.0f64;
            let mut all_ok = true;
            for (q, r) in q_segs.iter().zip(&route_segs) {
                if let Some(weight) = segment_matches(q, r) {
                    if *r != ":param" {
                        literal_matches += 1;
                    }
                    sum += weight;
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok && literal_matches > 0 {
                return 4.2 + 0.6 * (sum / q_segs.len() as f64);
            }
        }
        // Suffix match: e.g. `/orders/:id` matching `/api/v1/orders/:param`.
        if q_segs.len() < route_segs.len() {
            let offset = route_segs.len() - q_segs.len();
            let mut literal_matches = 0usize;
            let mut all_ok = true;
            for (q, r) in q_segs.iter().zip(&route_segs[offset..]) {
                if segment_matches(q, r).is_some() {
                    if *r != ":param" {
                        literal_matches += 1;
                    }
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok && literal_matches > 0 {
                return 3.2;
            }
            // Prefix match: e.g. `/api/orders` matching `/api/orders/:param`.
            let mut prefix_literals = 0usize;
            let mut prefix_ok = true;
            for (q, r) in q_segs.iter().zip(&route_segs) {
                if segment_matches(q, r).is_some() {
                    if *r != ":param" {
                        prefix_literals += 1;
                    }
                } else {
                    prefix_ok = false;
                    break;
                }
            }
            if prefix_ok && prefix_literals > 0 {
                return 2.2;
            }
        }
        // Query longer than route (e.g. `/api/orders/123` against `/api/orders`).
        if q_segs.len() > route_segs.len() {
            let mut prefix_literals = 0usize;
            let mut prefix_ok = true;
            for (q, r) in q_segs.iter().zip(&route_segs) {
                if segment_matches(q, r).is_some() {
                    if *r != ":param" {
                        prefix_literals += 1;
                    }
                } else {
                    prefix_ok = false;
                    break;
                }
            }
            if prefix_ok && prefix_literals > 0 {
                return 1.5;
            }
        }
        // Specific literal segment overlap (excluding generic `api`/`v1`).
        let mut shared = 0usize;
        let mut specific = 0usize;
        for q in q_segs {
            if is_generic_route_segment(q) {
                continue;
            }
            specific += 1;
            if route_segs
                .iter()
                .any(|r| *r != ":param" && segment_matches(q, r).is_some())
            {
                shared += 1;
            }
        }
        if shared > 0 && specific > 0 {
            return 1.2 * (shared as f64 / specific as f64);
        }
        return 0.0;
    }

    // Keyword-style route query (`"orders endpoint"`, `"order_service route"`).
    if query.concept_terms.is_empty() {
        return if query.method.is_some() { 1.0 } else { 0.0 };
    }
    let mut tokenizer = tokens::Tokenizer::default();
    let mut route_tokens = HashSet::<String>::new();
    let mut route_compacts = HashSet::<String>::new();
    for seg in &route_segs {
        if *seg == ":param" {
            continue;
        }
        let compact = tokens::compact_ident(seg);
        if !compact.is_empty() {
            route_compacts.insert(compact);
        }
        tokens::words(seg, |_, word| {
            tokenizer.word(word, |token| {
                route_tokens.insert(token.to_owned());
            });
        });
    }
    let mut handler_tokens = HashSet::<String>::new();
    let mut handler_compacts = HashSet::<String>::new();
    let tail = handler_name.rsplit("::").next().unwrap_or(handler_name);
    let tail_compact = tokens::compact_ident(tail);
    if !tail_compact.is_empty() {
        handler_compacts.insert(tail_compact);
    }
    tokens::words(handler_name, |_, word| {
        tokenizer.word(word, |token| {
            handler_tokens.insert(token.to_owned());
        });
    });

    let route_hits = query
        .concept_terms
        .iter()
        .filter(|term| route_tokens.contains(term.as_str()))
        .count()
        + query
            .compact_terms
            .iter()
            .filter(|compact| route_compacts.contains(compact.as_str()))
            .count();
    let handler_hits = query
        .concept_terms
        .iter()
        .filter(|term| handler_tokens.contains(term.as_str()))
        .count()
        + query
            .compact_terms
            .iter()
            .filter(|compact| handler_compacts.contains(compact.as_str()))
            .count();
    if route_hits == 0 && handler_hits == 0 {
        return 0.0;
    }
    let denom = (query.concept_terms.len() + query.compact_terms.len()).max(1) as f64;
    let route_ratio = (route_hits as f64 / denom).min(1.0);
    let handler_ratio = (handler_hits as f64 / denom).min(1.0);
    if route_hits > 0 {
        2.6 * route_ratio + 0.9 * handler_ratio
    } else {
        1.4 * handler_ratio
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MethodMatch {
    Exact,
    NameHint,
    Unknown,
    Mismatch,
}

fn contains_word_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    for start in 0..=hb.len() - nb.len() {
        if !hb[start..start + nb.len()].eq_ignore_ascii_case(nb) {
            continue;
        }
        let before_ok =
            start == 0 || !(hb[start - 1].is_ascii_alphanumeric() || hb[start - 1] == b'_');
        let end = start + nb.len();
        let after_ok = end == hb.len() || !(hb[end].is_ascii_alphanumeric() || hb[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// Detects explicit HTTP methods declared on a route annotation or registration
/// line across FastAPI, Flask, Express, Fastify, Hono, NestJS, Go, Spring,
/// ASP.NET, and Rust Axum/Actix/Rocket.
fn detect_methods_on_line(line: &str) -> Vec<HttpMethod> {
    const METHODS: [(HttpMethod, &str); 7] = [
        (HttpMethod::Get, "get"),
        (HttpMethod::Post, "post"),
        (HttpMethod::Put, "put"),
        (HttpMethod::Patch, "patch"),
        (HttpMethod::Delete, "delete"),
        (HttpMethod::Head, "head"),
        (HttpMethod::Options, "options"),
    ];
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut found = Vec::new();
    for (method, name) in METHODS {
        let nb = name.as_bytes();
        let mut matched = false;
        let mapping = format!("@{name}mapping");
        let aspnet = format!("[http{name}");
        let quote_dq = format!("\"{name}\"");
        let quote_sq = format!("'{name}'");
        let quote_dq_space = format!("\"{name} /");
        let quote_sq_space = format!("'{name} /");
        let method_const = format!("method::{name}");
        let req_method = format!("requestmethod.{name}");
        let rocket_upper = format!("({},", method.as_str());
        if lower.contains(&mapping)
            || lower.contains(&aspnet)
            || lower.contains(&quote_dq)
            || lower.contains(&quote_sq)
            || lower.contains(&quote_dq_space)
            || lower.contains(&quote_sq_space)
            || lower.contains(&method_const)
            || lower.contains(&req_method)
            || line.contains(&rocket_upper)
        {
            matched = true;
        } else if nb.len() < bytes.len() {
            // Check `.get(`, `@post(`, `#[post(`, or standalone `post(` / `get(`.
            for i in 0..=bytes.len() - nb.len() - 1 {
                if &bytes[i..i + nb.len()] == nb && bytes[i + nb.len()] == b'(' {
                    let before_ok =
                        i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    if before_ok {
                        matched = true;
                        break;
                    }
                }
            }
        }
        if matched {
            found.push(method);
        }
    }
    found
}

fn handler_method_hint(tail: &str, wanted: HttpMethod) -> bool {
    let lower = tail.to_ascii_lowercase();
    let prefixes: &[&str] = match wanted {
        HttpMethod::Get => &["get", "list", "fetch", "find", "show", "read", "index"],
        HttpMethod::Post => &["create", "post", "add", "new", "submit", "store"],
        HttpMethod::Put | HttpMethod::Patch => &["update", "edit", "patch", "put", "replace"],
        HttpMethod::Delete => &["delete", "remove", "destroy", "del"],
        HttpMethod::Head => &["head"],
        HttpMethod::Options => &["options"],
    };
    prefixes.iter().any(|prefix| {
        lower == *prefix
            || lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('_') || rest.starts_with('-'))
            || (tail.len() > prefix.len()
                && tail[..prefix.len()].eq_ignore_ascii_case(prefix)
                && tail.as_bytes()[prefix.len()].is_ascii_uppercase())
    })
}

fn handler_matches_method(
    workspace: &Workspace,
    index: &Index,
    handler_id: usize,
    wanted: HttpMethod,
    max_bytes: u64,
    texts: &mut HashMap<String, Option<String>>,
) -> MethodMatch {
    let def = &index.definitions[handler_id];
    let short_name = map::name(def);
    let tail = short_name.rsplit("::").next().unwrap_or(short_name);
    if let Some(exact) = HttpMethod::parse(tail) {
        return if exact == wanted {
            MethodMatch::Exact
        } else {
            MethodMatch::Mismatch
        };
    }
    if def.kind == "endpoint"
        && let Some((prefix, _)) = tail.split_once(' ')
        && let Some(exact) = HttpMethod::parse(prefix)
    {
        return if exact == wanted {
            MethodMatch::Exact
        } else {
            MethodMatch::Mismatch
        };
    }

    let mut load_text = |file: &str| -> Option<String> {
        texts
            .entry(file.to_owned())
            .or_insert_with(|| {
                workspace.source_path(file).ok().and_then(|path| {
                    justless_core::text::read_regular_text_capped(&path, max_bytes).ok()
                })
            })
            .clone()
    };

    if def.kind == "endpoint"
        && let Some(text) = load_text(&def.location.file)
        && let Some(decl_line) = text.lines().nth(def.declaration.saturating_sub(1))
    {
        let trimmed = decl_line.trim();
        if let Some((raw_key, _)) = trimmed.split_once(':') {
            let key = raw_key.trim().trim_matches(['"', '\'']);
            if let Some(exact) = HttpMethod::parse(key) {
                return if exact == wanted {
                    MethodMatch::Exact
                } else {
                    MethodMatch::Mismatch
                };
            }
        }
    }

    let mut declared = Vec::<HttpMethod>::new();
    if let Some(text) = load_text(&def.location.file) {
        let lines: Vec<&str> = text.lines().collect();
        let from = def.location.start.saturating_sub(6).max(1);
        let to = (def.location.start + 2)
            .min(def.location.end)
            .min(lines.len());
        for line_no in from..=to {
            if let Some(line) = lines.get(line_no.saturating_sub(1)) {
                for m in detect_methods_on_line(line) {
                    if !declared.contains(&m) {
                        declared.push(m);
                    }
                }
            }
        }
        // Express/Fastify/Hono/Go/Axum route registrations in the same file.
        if declared.is_empty() && tail.len() >= 2 {
            for (idx, line) in lines.iter().enumerate() {
                let line_no = idx + 1;
                if (def.location.start..=def.location.end).contains(&line_no) {
                    continue;
                }
                if contains_word_ci(line, tail) {
                    for m in detect_methods_on_line(line) {
                        if !declared.contains(&m) {
                            declared.push(m);
                        }
                    }
                }
            }
        }
    }

    // Cross-file router registration (e.g. Axum `router.rs` referencing `handlers::create_order`).
    if declared.is_empty() {
        for edge in index.incoming(handler_id) {
            if edge.kind == Kind::Route {
                continue;
            }
            if let Some(text) = load_text(&edge.location.file) {
                let lines: Vec<&str> = text.lines().collect();
                let from = edge.location.start.saturating_sub(2).max(1);
                let to = (edge.location.start + 1).min(lines.len());
                for line_no in from..=to {
                    if let Some(line) = lines.get(line_no.saturating_sub(1)) {
                        for m in detect_methods_on_line(line) {
                            if !declared.contains(&m) {
                                declared.push(m);
                            }
                        }
                    }
                }
            }
        }
    }

    if !declared.is_empty() {
        return if declared.contains(&wanted) {
            MethodMatch::Exact
        } else {
            MethodMatch::Mismatch
        };
    }

    if handler_method_hint(tail, wanted) {
        MethodMatch::NameHint
    } else {
        MethodMatch::Unknown
    }
}

fn build_route_hit(
    workspace: &Workspace,
    index: &Index,
    handler_id: usize,
    score: f64,
    question: &Question,
    max_bytes: u64,
    texts: &mut HashMap<String, Option<String>>,
) -> Option<Hit> {
    let def = &index.definitions[handler_id];
    let file = def.location.file.as_str();
    let text = texts
        .entry(file.to_owned())
        .or_insert_with(|| {
            workspace.source_path(file).ok().and_then(|path| {
                justless_core::text::read_regular_text_capped(&path, max_bytes).ok()
            })
        })
        .as_deref()?;
    let all_lines: Vec<&str> = text.lines().collect();
    if all_lines.is_empty() {
        return None;
    }
    let start = def.location.start.clamp(1, all_lines.len());
    let end = def.location.end.clamp(start, all_lines.len());
    let masked = chunks::sensitive_lines(file, &all_lines);
    let lines: Vec<(usize, &str)> = (start..=end)
        .filter_map(|number| Some((number, *all_lines.get(number - 1)?)))
        .filter(|&(number, _)| masked.get(number - 1) != Some(&true))
        .collect();
    let raw_name = map::name(def);
    let name = if justless_core::redact::finds_secret(raw_name)
        || chunks::line_may_show_credential(raw_name)
    {
        file.rsplit('/').next().unwrap_or(file).to_owned()
    } else {
        raw_name.to_owned()
    };
    let kind = if def.test {
        "test".to_owned()
    } else {
        def.kind.clone()
    };
    let header = format!("{file} {kind} {name}");
    let idf = vec![1.0; question.terms.len()];
    let empty_nums = HashSet::new();
    let empty_texts = HashSet::new();
    let mut picked_lines =
        snippet::lines_excluding(&lines, question, &idf, &header, &empty_nums, &empty_texts);
    if picked_lines.is_empty() {
        for &(number, line) in lines
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .take(2)
        {
            picked_lines.push((number, snippet::plain(line)));
        }
    }
    let bytes = text
        .split_inclusive('\n')
        .skip(start - 1)
        .take(end + 1 - start)
        .map(str::len)
        .sum();
    Some(Hit {
        source: Source::Code,
        location: Location {
            file: file.to_owned(),
            start,
            end,
        },
        run: None,
        status: None,
        kind,
        name,
        score,
        lines: picked_lines,
        bytes: Some(bytes),
        same: Vec::new(),
    })
}

fn methods_compatible(found: &[HttpMethod], wanted: HttpMethod, soft: bool) -> bool {
    if found.contains(&wanted) {
        return true;
    }
    soft && matches!(wanted, HttpMethod::Put | HttpMethod::Patch)
        && found
            .iter()
            .any(|m| matches!(m, HttpMethod::Put | HttpMethod::Patch))
}

fn caller_edge_method_match(
    workspace: &Workspace,
    def: &crate::index::Definition,
    call_line: usize,
    wanted: HttpMethod,
    soft: bool,
    max_bytes: u64,
    texts: &mut HashMap<String, Option<String>>,
) -> MethodMatch {
    let text = texts
        .entry(def.location.file.clone())
        .or_insert_with(|| {
            workspace
                .source_path(&def.location.file)
                .ok()
                .and_then(|path| {
                    justless_core::text::read_regular_text_capped(&path, max_bytes).ok()
                })
        })
        .clone();
    if let Some(text) = text {
        let lines: Vec<&str> = text.lines().collect();
        let mut declared = Vec::new();
        // Inspect the call line itself first; only scan continuation lines when
        // the call spans multiple lines (e.g. `fetch(url, {\n  method: 'POST'\n})`),
        // so a neighboring statement on the next line never poisons a single-line call.
        if let Some(call_text) = lines.get(call_line.saturating_sub(1)) {
            for m in detect_methods_on_line(call_text) {
                if !declared.contains(&m) {
                    declared.push(m);
                }
            }
            let trimmed = call_text.trim_end();
            let opens = call_text
                .bytes()
                .filter(|b| matches!(b, b'(' | b'{'))
                .count();
            let closes = call_text
                .bytes()
                .filter(|b| matches!(b, b')' | b'}'))
                .count();
            let multiline_call = opens > closes || trimmed.ends_with([',', '{', '(']);
            if declared.is_empty() && multiline_call {
                let to = (call_line + 2).min(lines.len());
                for line_no in (call_line + 1)..=to {
                    if let Some(line) = lines.get(line_no.saturating_sub(1)) {
                        for m in detect_methods_on_line(line) {
                            if !declared.contains(&m) {
                                declared.push(m);
                            }
                        }
                    }
                }
            }
        }
        if !declared.is_empty() {
            return if methods_compatible(&declared, wanted, soft) {
                MethodMatch::Exact
            } else {
                MethodMatch::Mismatch
            };
        }
    }
    let short_name = map::name(def);
    let tail = short_name.rsplit("::").next().unwrap_or(short_name);
    if handler_method_hint(tail, wanted) {
        MethodMatch::NameHint
    } else {
        MethodMatch::Unknown
    }
}

fn apply_route_boost(
    workspace: &Workspace,
    index: &Index,
    overlay: &graph::GraphOverlay,
    query: &RouteQuery,
    question: &Question,
    limit: usize,
    ranking: &mut Ranking,
) -> Vec<usize> {
    let max_bytes = workspace.settings().map_or(
        justless_core::workspace::Settings::default().max_file_bytes,
        |s| s.max_file_bytes,
    );
    let mut texts = HashMap::<String, Option<String>>::new();
    let mut best_by_handler = BTreeMap::<usize, f64>::new();

    for (route_template, handler_id) in index.routes() {
        let def = &index.definitions[handler_id];
        if def.kind == "file" {
            continue;
        }
        let mut route_score = score_route_match(query, route_template, map::name(def));
        if route_score <= 0.0 {
            continue;
        }
        if let Some(wanted) = query.method {
            match handler_matches_method(
                workspace, index, handler_id, wanted, max_bytes, &mut texts,
            ) {
                MethodMatch::Exact => route_score += 2.0,
                MethodMatch::NameHint => route_score += 0.5,
                MethodMatch::Mismatch => route_score = (route_score - 1.2).max(0.25),
                MethodMatch::Unknown => {}
            }
        } else if let Some(hinted) = query.inferred_method {
            let mut matched =
                handler_matches_method(workspace, index, handler_id, hinted, max_bytes, &mut texts);
            if matched == MethodMatch::Mismatch && hinted == HttpMethod::Put {
                let patch = handler_matches_method(
                    workspace,
                    index,
                    handler_id,
                    HttpMethod::Patch,
                    max_bytes,
                    &mut texts,
                );
                if matches!(patch, MethodMatch::Exact | MethodMatch::NameHint) {
                    matched = patch;
                }
            }
            match matched {
                MethodMatch::Exact => route_score += 0.8,
                MethodMatch::NameHint => route_score += 0.4,
                MethodMatch::Mismatch => route_score = (route_score - 0.5).max(0.25),
                MethodMatch::Unknown => {}
            }
        }
        if def.test {
            route_score *= 0.6;
        }
        best_by_handler
            .entry(handler_id)
            .and_modify(|current| {
                if route_score > *current {
                    *current = route_score;
                }
            })
            .or_insert(route_score);
    }

    // Also evaluate Protobuf `google.api.http` REST routes extracted from `.proto` RPCs.
    for &(proto_method, ref route_template, rpc_id) in &overlay.proto_routes {
        let def = &index.definitions[rpc_id];
        if def.kind == "file" {
            continue;
        }
        let mut route_score = score_route_match(query, route_template, map::name(def));
        if route_score <= 0.0 {
            continue;
        }
        if let Some(wanted) = query.method {
            if let Some(actual) = proto_method {
                if actual == wanted {
                    route_score += 2.0;
                } else {
                    route_score = (route_score - 1.2).max(0.25);
                }
            }
        } else if let Some(hinted) = query.inferred_method
            && let Some(actual) = proto_method
        {
            if actual == hinted || (hinted == HttpMethod::Put && actual == HttpMethod::Patch) {
                route_score += 0.8;
            } else {
                route_score = (route_score - 0.5).max(0.25);
            }
        }
        best_by_handler
            .entry(rpc_id)
            .and_modify(|current| {
                if route_score > *current {
                    *current = route_score;
                }
            })
            .or_insert(route_score);
    }

    if best_by_handler.is_empty() {
        return Vec::new();
    }

    let mut matched_routes: Vec<(usize, f64)> =
        best_by_handler.iter().map(|(&id, &s)| (id, s)).collect();
    matched_routes.sort_by(|&(a_id, a_score), &(b_id, b_score)| {
        b_score
            .total_cmp(&a_score)
            .then_with(|| {
                index.definitions[a_id]
                    .location
                    .cmp(&index.definitions[b_id].location)
            })
            .then(a_id.cmp(&b_id))
    });

    // Also give a secondary boost (strictly below primary route handlers and
    // OpenAPI operations) to direct `Kind::Route` callers (e.g. frontend
    // `fetch`/`axios`) and OpenAPI-linked backend handlers so route queries
    // surface the operation, handler, and caller together.
    let top_route_score = matched_routes[0].1;
    let wanted_method = query.method.or(query.inferred_method);
    let soft_method = query.method.is_none();
    let mut caller_boosts = BTreeMap::<usize, f64>::new();
    for &(handler_id, handler_score) in matched_routes
        .iter()
        .take(4)
        .filter(|&&(_, score)| score >= top_route_score * 0.75)
    {
        let handler_is_openapi = index.definitions[handler_id].kind == "endpoint";
        for edge in index
            .incoming(handler_id)
            .chain(overlay.incoming(handler_id))
        {
            if edge.kind != Kind::Route {
                continue;
            }
            let Some(caller_id) = edge.from else {
                continue;
            };
            if caller_id == handler_id || best_by_handler.contains_key(&caller_id) {
                continue;
            }
            let cdef = &index.definitions[caller_id];
            if cdef.test || matches!(cdef.kind.as_str(), "file" | "endpoint") {
                continue;
            }
            let method_ok = match wanted_method {
                Some(wanted) => {
                    caller_edge_method_match(
                        workspace,
                        cdef,
                        edge.location.start,
                        wanted,
                        soft_method,
                        max_bytes,
                        &mut texts,
                    ) != MethodMatch::Mismatch
                }
                None => true,
            };
            if !method_ok {
                continue;
            }
            let weight = if handler_is_openapi
                && index
                    .outgoing(caller_id)
                    .chain(overlay.outgoing(caller_id))
                    .any(|e| e.kind == Kind::Route && e.to == handler_id)
                && index
                    .incoming(caller_id)
                    .chain(overlay.incoming(caller_id))
                    .any(|e| e.kind == Kind::Route)
            {
                0.85
            } else {
                0.60
            };
            let caller_score = handler_score * weight;
            caller_boosts
                .entry(caller_id)
                .and_modify(|s| {
                    if caller_score > *s {
                        *s = caller_score;
                    }
                })
                .or_insert(caller_score);
        }
    }

    let base_score = ranking
        .hits
        .iter()
        .filter(|h| h.run.is_none())
        .map(|h| h.score)
        .fold(1.0f64, f64::max);

    let (log_hits, mut source_hits): (Vec<Hit>, Vec<Hit>) =
        ranking.hits.drain(..).partition(|hit| hit.run.is_some());

    let mut all_boosts: Vec<(usize, f64)> = matched_routes.clone();
    all_boosts.extend(caller_boosts);

    for &(handler_id, route_score) in &all_boosts {
        let def = &index.definitions[handler_id];
        let bonus = base_score * route_score;
        if let Some(existing) = source_hits.iter_mut().find(|h| {
            h.source == Source::Code
                && h.location.file == def.location.file
                && h.location.start <= def.location.end
                && def.location.start <= h.location.end
                && (h.name == map::name(def)
                    || (h.location.start == def.location.start
                        && h.location.end == def.location.end))
        }) {
            existing.score += bonus;
        } else if let Some(injected) = build_route_hit(
            workspace, index, handler_id, bonus, question, max_bytes, &mut texts,
        ) {
            source_hits.push(injected);
            ranking.total += 1;
        }
    }

    source_hits.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.location.file.cmp(&right.location.file))
            .then(left.location.start.cmp(&right.location.start))
            .then(left.location.end.cmp(&right.location.end))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.kind.cmp(&right.kind))
    });

    // Respect the two-per-file cap and avoid overlapping same-file duplicates.
    let mut kept_source = Vec::with_capacity(limit.min(source_hits.len()));
    let mut per_file = HashMap::<String, Vec<(usize, usize)>>::new();
    for hit in source_hits {
        let spans = per_file.entry(hit.location.file.clone()).or_default();
        if spans
            .iter()
            .any(|&(s, e)| s <= hit.location.end && hit.location.start <= e)
        {
            continue;
        }
        if spans.len() >= 2 {
            continue;
        }
        spans.push((hit.location.start, hit.location.end));
        kept_source.push(hit);
        if kept_source.len() == limit {
            break;
        }
    }

    ranking.hits = log_hits;
    ranking.hits.extend(kept_source);

    // Move route path tokens (such as concrete `:param` values like `123`) from
    // `unmatched` into `matched` when a route template matched them.
    if query.template.is_some() {
        let mut promoted = Vec::new();
        ranking.unmatched.retain(|word| {
            let in_route = query
                .segments
                .iter()
                .any(|seg| seg.eq_ignore_ascii_case(word))
                || query
                    .method
                    .is_some_and(|m| m.as_str().eq_ignore_ascii_case(word));
            if in_route {
                promoted.push(word.clone());
                false
            } else {
                true
            }
        });
        for word in promoted {
            if !ranking.matched.contains(&word) {
                ranking.matched.push(word);
            }
        }
    }

    matched_routes
        .into_iter()
        .filter(|&(_, score)| score >= top_route_score * 0.75)
        .map(|(id, _)| id)
        .collect()
}

fn anchor_hit(index: &Index, id: usize, score: f64) -> Hit {
    let def = &index.definitions[id];
    Hit {
        source: Source::Code,
        location: def.location.clone(),
        run: None,
        status: None,
        kind: if def.test {
            "test".to_owned()
        } else {
            def.kind.clone()
        },
        name: map::name(def).to_owned(),
        score,
        lines: Vec::new(),
        bytes: None,
        same: Vec::new(),
    }
}

/// Traces code-graph paths for `lookup --graph` and relational queries. When
/// HTTP route handlers/OpenAPI operations, Protobuf `google.api.http` RPCs,
/// Rust traits, AsyncAPI channels, or SQL/ORM/Prisma tables matched the query,
/// augments the trace seed pool with upstream callers and downstream targets
/// so `--graph` surfaces complete cross-layer flows without mega-hub detours.
#[cfg(test)]
fn trace_for_lookup(
    index: &Index,
    question: &str,
    hits: &[Hit],
    route_handlers: &[usize],
    explicit_graph: bool,
) -> Vec<graph::GraphPath> {
    trace_for_lookup_with_overlay(
        index,
        &graph::GraphOverlay::default(),
        question,
        hits,
        route_handlers,
        explicit_graph,
    )
}

fn trace_for_lookup_with_overlay(
    index: &Index,
    overlay: &graph::GraphOverlay,
    question: &str,
    hits: &[Hit],
    route_handlers: &[usize],
    explicit_graph: bool,
) -> Vec<graph::GraphPath> {
    let relational = graph::is_relational_question(question);
    if relational {
        return graph::trace_in_with_overlay(index, overlay, question, hits);
    }

    let mut handlers: Vec<usize> = route_handlers.to_vec();
    if handlers.is_empty() && explicit_graph {
        let mut route_set: HashSet<usize> = index.routes().map(|(_, id)| id).collect();
        route_set.extend(overlay.proto_routes.iter().map(|&(_, _, id)| id));
        for hit in hits.iter().take(4) {
            if hit.source != Source::Code {
                continue;
            }
            for id in index.at(&hit.location) {
                if route_set.contains(&id) && !handlers.contains(&id) {
                    handlers.push(id);
                    break;
                }
            }
        }
    }

    let mut trace_hits: Vec<Hit> = hits.to_vec();
    let top_score = trace_hits
        .iter()
        .filter(|h| h.source == Source::Code)
        .map(|h| h.score)
        .fold(1.0f64, f64::max);
    let mut existing = HashSet::<(String, usize, usize)>::new();
    for h in &trace_hits {
        if h.source == Source::Code {
            existing.insert((h.location.file.clone(), h.location.start, h.location.end));
        }
    }
    let mut push_anchor = |id: usize, weight: f64| {
        let def = &index.definitions[id];
        let key = (
            def.location.file.clone(),
            def.location.start,
            def.location.end,
        );
        if existing.insert(key) {
            trace_hits.push(anchor_hit(index, id, top_score * weight));
        }
    };

    // 1. Cross-layer HTTP / OpenAPI / Protobuf `google.api.http` / Backend / SQL anchoring.
    let mut expanded_handlers = Vec::<usize>::new();
    for &handler_id in handlers.iter().take(4) {
        if !expanded_handlers.contains(&handler_id) {
            expanded_handlers.push(handler_id);
        }
        // An OpenAPI endpoint's implementing backend handlers (or Protobuf `google.api.http`
        // RPCs) point TO it via `Kind::Route`; include them so we also trace callers and SQL.
        if index.definitions[handler_id].kind == "endpoint" {
            let mut impls: Vec<usize> = index
                .incoming(handler_id)
                .chain(overlay.incoming(handler_id))
                .filter(|edge| edge.kind == Kind::Route)
                .filter_map(|edge| edge.from)
                .filter(|&caller| {
                    caller != handler_id
                        && !matches!(index.definitions[caller].kind.as_str(), "file" | "endpoint")
                        && !index.definitions[caller].test
                })
                .collect();
            impls.sort_by_key(|&id| (&index.definitions[id].location, id));
            impls.dedup();
            for impl_id in impls.into_iter().take(2) {
                if !expanded_handlers.contains(&impl_id) {
                    expanded_handlers.push(impl_id);
                }
            }
        }
    }

    for &handler_id in expanded_handlers.iter().take(6) {
        push_anchor(handler_id, 0.95);
        // Upstream cross-layer `Kind::Route` callers (frontend fetch/axios, or
        // backend handlers / Protobuf RPCs implementing an OpenAPI endpoint),
        // prioritizing distinct files so one layer does not crowd out another.
        let mut callers: Vec<usize> = index
            .incoming(handler_id)
            .chain(overlay.incoming(handler_id))
            .filter(|edge| edge.kind == Kind::Route)
            .filter_map(|edge| edge.from)
            .filter(|&caller| {
                caller != handler_id
                    && index.definitions[caller].kind != "file"
                    && !index.definitions[caller].test
            })
            .collect();
        callers.sort_by_key(|&id| (&index.definitions[id].location, id));
        callers.dedup();
        let mut seen_caller_files = HashSet::<&str>::new();
        let mut picked_callers = 0usize;
        for &caller_id in &callers {
            let file = index.definitions[caller_id].location.file.as_str();
            if seen_caller_files.insert(file) {
                push_anchor(caller_id, 0.88);
                picked_callers += 1;
                if picked_callers == 3 {
                    break;
                }
            }
        }

        // Downstream OpenAPI endpoints (`Kind::Route`), SQL tables/views
        // (`Kind::Data`), OpenAPI schemas, and cross-file services within 3 hops.
        let mut visited = BTreeSet::from([handler_id]);
        let mut queue = VecDeque::from([(handler_id, 0usize)]);
        let mut spec_targets = Vec::<(usize, usize)>::new();
        let mut data_targets = Vec::<(usize, usize)>::new();
        let mut schema_targets = Vec::<(usize, usize)>::new();
        let mut service_targets = Vec::<(usize, usize)>::new();
        let handler_file = index.definitions[handler_id].location.file.as_str();
        while let Some((curr, depth)) = queue.pop_front() {
            if depth >= 3 {
                continue;
            }
            for edge in index.outgoing(curr).chain(overlay.outgoing(curr)) {
                let to = edge.to;
                let to_def = &index.definitions[to];
                if to_def.test || matches!(to_def.kind.as_str(), "file" | "module") {
                    continue;
                }
                if edge.kind == Kind::Route && to_def.kind == "endpoint" {
                    spec_targets.push((depth + 1, to));
                } else if edge.kind == Kind::Data {
                    data_targets.push((depth + 1, to));
                } else if to_def.kind == "schema" {
                    schema_targets.push((depth + 1, to));
                } else if to_def.location.file != handler_file {
                    service_targets.push((depth + 1, to));
                }
                if visited.insert(to) {
                    queue.push_back((to, depth + 1));
                }
            }
        }
        spec_targets.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
        spec_targets.dedup_by_key(|item| item.1);
        for (_, id) in spec_targets.iter().take(2) {
            push_anchor(*id, 0.90);
        }
        data_targets.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
        data_targets.dedup_by_key(|item| item.1);
        for (_, id) in data_targets.iter().take(3) {
            push_anchor(*id, 0.86);
        }
        if data_targets.is_empty() {
            schema_targets.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
            schema_targets.dedup_by_key(|item| item.1);
            for (_, id) in schema_targets.iter().take(1) {
                push_anchor(*id, 0.84);
            }
            service_targets.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
            service_targets.dedup_by_key(|item| item.1);
            for (_, id) in service_targets.into_iter().take(2) {
                push_anchor(id, 0.84);
            }
        }
    }

    // 2. Rust trait-dispatch anchoring for explicit `--graph` queries: connect
    //    trait definitions/methods to their `&dyn Trait`/`<T: Trait>` callers
    //    and concrete `impl Trait for Concrete` implementations.
    if explicit_graph {
        let mut trait_methods = Vec::<usize>::new();
        let mut push_tm = |tm_id: usize| {
            if !trait_methods.contains(&tm_id) {
                trait_methods.push(tm_id);
            }
        };
        let mut inspect_seed = |id: usize| {
            let def = &index.definitions[id];
            if !def.location.file.ends_with(".rs") || def.test {
                return;
            }
            if def.kind == "trait" {
                for tm_id in rust_trait_methods(index, id) {
                    push_tm(tm_id);
                }
            } else if parent_rust_trait(index, id).is_some() {
                push_tm(id);
            } else if def.kind == "method" {
                for edge in index.incoming(id) {
                    if is_trait_dispatch_edge(index, edge)
                        && let Some(tm_id) = edge.from
                    {
                        push_tm(tm_id);
                    }
                }
            }
        };
        for hit in hits.iter().take(6) {
            if hit.source != Source::Code {
                continue;
            }
            for id in index.at(&hit.location) {
                let def = &index.definitions[id];
                if def.kind != "file" {
                    inspect_seed(id);
                    if def.kind == "trait" || parent_rust_trait(index, id).is_some() {
                        break;
                    }
                }
            }
        }
        for piece in question.split_whitespace() {
            let clean = piece.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '?' | '!' | '.' | ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
                )
            });
            if clean.len() >= 2
                && let Ok(id) = index.select(clean)
            {
                inspect_seed(id);
            }
        }
        for tm_id in trait_methods.into_iter().take(4) {
            push_anchor(tm_id, 0.94);
            let mut callers: Vec<usize> = index
                .incoming(tm_id)
                .filter(|edge| is_call(edge.kind) && !is_trait_dispatch_edge(index, edge))
                .filter_map(|edge| edge.from)
                .filter(|&caller| {
                    caller != tm_id
                        && index.definitions[caller].kind != "file"
                        && !index.definitions[caller].test
                })
                .collect();
            callers.sort_by_key(|&id| (&index.definitions[id].location, id));
            callers.dedup();
            for caller_id in callers.into_iter().take(2) {
                push_anchor(caller_id, 0.90);
            }
            let mut impls: Vec<usize> = index
                .outgoing(tm_id)
                .filter(|edge| is_trait_dispatch_edge(index, edge))
                .map(|edge| edge.to)
                .filter(|&imp| !index.definitions[imp].test)
                .collect();
            impls.sort_by_key(|&id| (&index.definitions[id].location, id));
            impls.dedup();
            for impl_id in impls.into_iter().take(3) {
                push_anchor(impl_id, 0.88);
            }
        }
    }

    // 3. AsyncAPI 2.x/3.x anchoring for explicit `--graph` queries: connect
    //    AsyncAPI channels (including 3.x `address` aliases), operations,
    //    messages, and schemas to their cross-language code consumers and
    //    producers without mega-hub detours.
    if explicit_graph {
        let is_asyncapi_def = |id: usize| {
            let def = &index.definitions[id];
            def.kind != "file"
                && index.idl_language(&def.location.file) == Some(IdlLanguage::AsyncApi)
        };
        let mut asyncapi_seeds = BTreeMap::<usize, f64>::new();
        let mut push_seed = |id: usize, score: f64| {
            if is_asyncapi_def(id) {
                asyncapi_seeds
                    .entry(id)
                    .and_modify(|curr| {
                        if score > *curr {
                            *curr = score;
                        }
                    })
                    .or_insert(score);
            }
        };
        for hit in hits.iter().take(6) {
            let Some(id) = graph::hit_definition(index, hit) else {
                continue;
            };
            if is_asyncapi_def(id) {
                push_seed(id, hit.score);
                continue;
            }
            let def = &index.definitions[id];
            if def.kind == "file" || def.test {
                continue;
            }
            for edge in index.outgoing(id) {
                if is_asyncapi_def(edge.to) {
                    push_seed(edge.to, hit.score * 0.95);
                } else if index.definitions[edge.to].kind != "file"
                    && !index.definitions[edge.to].test
                    && index.incoming(edge.to).count() <= 16
                {
                    for next in index.outgoing(edge.to) {
                        if is_asyncapi_def(next.to) {
                            push_seed(next.to, hit.score * 0.92);
                        }
                    }
                }
            }
        }
        for piece in question.split_whitespace() {
            let clean = piece.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '?' | '!' | '.' | ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
                )
            });
            if clean.len() >= 2
                && let Ok(id) = index.select(clean)
            {
                push_seed(id, top_score);
            }
        }

        let mut ranked_seeds: Vec<(usize, f64)> = asyncapi_seeds.into_iter().collect();
        ranked_seeds.sort_by(|&(a_id, a_score), &(b_id, b_score)| {
            b_score
                .total_cmp(&a_score)
                .then_with(|| {
                    index.definitions[a_id]
                        .location
                        .cmp(&index.definitions[b_id].location)
                })
                .then(a_id.cmp(&b_id))
        });
        let top_seed_score = ranked_seeds.first().map_or(0.0, |&(_, s)| s);

        for (seed_id, seed_score) in ranked_seeds
            .into_iter()
            .take(3)
            .filter(|&(_, score)| score >= top_seed_score * 0.65)
        {
            let scale = (seed_score / top_score).clamp(0.25, 1.0);
            push_anchor(seed_id, 0.95 * scale);
            // Walk up to 3 hops within AsyncAPI (`channel <-> operation <-> message <-> schema`).
            let mut visited = BTreeSet::from([seed_id]);
            let mut queue = VecDeque::from([(seed_id, 0usize)]);
            let mut cluster = vec![(0usize, seed_id)];
            while let Some((curr, depth)) = queue.pop_front() {
                if depth >= 3 || cluster.len() >= 12 {
                    continue;
                }
                let mut neighbors: Vec<usize> = index
                    .outgoing(curr)
                    .map(|edge| edge.to)
                    .chain(index.incoming(curr).filter_map(|edge| edge.from))
                    .filter(|&nb| nb != curr && is_asyncapi_def(nb))
                    .collect();
                neighbors.sort_by_key(|&id| (&index.definitions[id].location, id));
                neighbors.dedup();
                for nb in neighbors {
                    if visited.insert(nb) {
                        cluster.push((depth + 1, nb));
                        queue.push_back((nb, depth + 1));
                        if cluster.len() >= 12 {
                            break;
                        }
                    }
                }
            }

            let mut asyncapi_neighbors: Vec<(usize, usize)> = cluster
                .iter()
                .copied()
                .filter(|&(_, id)| id != seed_id)
                .collect();
            asyncapi_neighbors.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
            for (depth, aid) in asyncapi_neighbors.into_iter().take(4) {
                let weight = if depth == 1 { 0.91 } else { 0.87 };
                push_anchor(aid, weight * scale);
            }

            // Pull in cross-language code producers/consumers linked to this AsyncAPI cluster.
            let mut code_links = Vec::<(usize, usize)>::new();
            for &(depth, aid) in &cluster {
                for edge in index.incoming(aid) {
                    let Some(caller_id) = edge.from else {
                        continue;
                    };
                    if caller_id == aid || is_asyncapi_def(caller_id) {
                        continue;
                    }
                    let cdef = &index.definitions[caller_id];
                    if cdef.kind == "file" || cdef.test {
                        continue;
                    }
                    code_links.push((depth, caller_id));
                }
            }
            code_links.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
            code_links.dedup_by_key(|item| item.1);

            let mut seen_code_files = HashSet::<&str>::new();
            let mut picked_code = Vec::<usize>::new();
            for &(_, code_id) in &code_links {
                let file = index.definitions[code_id].location.file.as_str();
                if seen_code_files.insert(file) {
                    picked_code.push(code_id);
                    if picked_code.len() == 4 {
                        break;
                    }
                }
            }
            if picked_code.len() < 4 {
                for &(_, code_id) in &code_links {
                    if !picked_code.contains(&code_id) {
                        picked_code.push(code_id);
                        if picked_code.len() == 4 {
                            break;
                        }
                    }
                }
            }

            for code_id in picked_code {
                push_anchor(code_id, 0.92 * scale);
                let cdef = &index.definitions[code_id];
                if matches!(
                    cdef.kind.as_str(),
                    "struct" | "class" | "interface" | "type" | "enum" | "constant"
                ) && index.incoming(code_id).count() <= 16
                {
                    let mut fn_callers: Vec<usize> = index
                        .incoming(code_id)
                        .filter_map(|edge| edge.from)
                        .filter(|&caller| {
                            caller != code_id
                                && !is_asyncapi_def(caller)
                                && index.definitions[caller].kind != "file"
                                && !index.definitions[caller].test
                        })
                        .collect();
                    fn_callers.sort_by_key(|&id| (&index.definitions[id].location, id));
                    fn_callers.dedup();
                    for fn_id in fn_callers.into_iter().take(2) {
                        push_anchor(fn_id, 0.90 * scale);
                    }
                }
            }
        }
    }

    // 4. OpenAPI 3.1 `webhooks` / `components.pathItems` / schema anchoring for
    //    explicit `--graph` queries: connect OpenAPI webhook endpoints and
    //    reusable pathItems to their `$ref` schemas and cross-language handlers.
    if explicit_graph && route_handlers.is_empty() {
        let is_openapi_def = |id: usize| {
            let def = &index.definitions[id];
            def.kind != "file"
                && index.idl_language(&def.location.file) == Some(IdlLanguage::OpenApi)
        };
        let mut oa_seeds = BTreeMap::<usize, f64>::new();
        let mut push_oa = |id: usize, score: f64| {
            if is_openapi_def(id) {
                oa_seeds
                    .entry(id)
                    .and_modify(|curr| {
                        if score > *curr {
                            *curr = score;
                        }
                    })
                    .or_insert(score);
            }
        };
        for hit in hits.iter().take(3) {
            if hit.score < top_score * 0.55 {
                continue;
            }
            let Some(id) = graph::hit_definition(index, hit) else {
                continue;
            };
            if is_openapi_def(id) {
                push_oa(id, hit.score);
                continue;
            }
            let def = &index.definitions[id];
            if def.kind == "file" || def.test {
                continue;
            }
            for edge in index.outgoing(id).chain(overlay.outgoing(id)) {
                if is_openapi_def(edge.to) {
                    push_oa(edge.to, hit.score * 0.95);
                }
            }
        }
        for piece in question.split_whitespace() {
            let clean = piece.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '?' | '!' | '.' | ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
                )
            });
            if clean.len() >= 2
                && let Ok(id) = index.select(clean)
            {
                push_oa(id, top_score);
            }
        }
        let mut ranked_oa: Vec<(usize, f64)> = oa_seeds.into_iter().collect();
        ranked_oa.sort_by(|&(a_id, a_score), &(b_id, b_score)| {
            b_score
                .total_cmp(&a_score)
                .then_with(|| {
                    index.definitions[a_id]
                        .location
                        .cmp(&index.definitions[b_id].location)
                })
                .then(a_id.cmp(&b_id))
        });
        let top_oa_score = ranked_oa.first().map_or(0.0, |&(_, s)| s);
        for (seed_id, seed_score) in ranked_oa
            .into_iter()
            .take(3)
            .filter(|&(_, score)| score >= top_oa_score * 0.65)
        {
            let scale = (seed_score / top_score).clamp(0.25, 1.0);
            push_anchor(seed_id, 0.95 * scale);
            let mut visited = BTreeSet::from([seed_id]);
            let mut queue = VecDeque::from([(seed_id, 0usize)]);
            let mut cluster = vec![(0usize, seed_id)];
            while let Some((curr, depth)) = queue.pop_front() {
                if depth >= 2 || cluster.len() >= 8 {
                    continue;
                }
                let mut neighbors: Vec<usize> = index
                    .outgoing(curr)
                    .map(|e| e.to)
                    .chain(index.incoming(curr).filter_map(|e| e.from))
                    .filter(|&nb| nb != curr && is_openapi_def(nb))
                    .collect();
                neighbors.sort_by_key(|&id| (&index.definitions[id].location, id));
                neighbors.dedup();
                for nb in neighbors {
                    if visited.insert(nb) {
                        cluster.push((depth + 1, nb));
                        queue.push_back((nb, depth + 1));
                        if cluster.len() >= 8 {
                            break;
                        }
                    }
                }
            }
            for &(depth, oid) in cluster.iter().filter(|&&(_, id)| id != seed_id).take(3) {
                let w = if depth == 1 { 0.91 } else { 0.87 };
                push_anchor(oid, w * scale);
            }
            let mut code_links = Vec::<(usize, usize)>::new();
            for &(depth, oid) in &cluster {
                for edge in index.incoming(oid).chain(overlay.incoming(oid)) {
                    let Some(caller_id) = edge.from else {
                        continue;
                    };
                    if caller_id == oid || is_openapi_def(caller_id) {
                        continue;
                    }
                    let cdef = &index.definitions[caller_id];
                    if cdef.kind == "file" || cdef.test {
                        continue;
                    }
                    code_links.push((depth, caller_id));
                }
            }
            code_links.sort_by_key(|&(d, id)| (d, &index.definitions[id].location, id));
            code_links.dedup_by_key(|item| item.1);
            let mut seen_files = HashSet::<&str>::new();
            let mut picked = Vec::<usize>::new();
            for &(_, code_id) in &code_links {
                if seen_files.insert(index.definitions[code_id].location.file.as_str()) {
                    picked.push(code_id);
                    if picked.len() == 4 {
                        break;
                    }
                }
            }
            for code_id in picked {
                push_anchor(code_id, 0.92 * scale);
                let cdef = &index.definitions[code_id];
                if matches!(
                    cdef.kind.as_str(),
                    "struct" | "class" | "interface" | "type" | "enum" | "record"
                ) && index.incoming(code_id).count() <= 16
                {
                    let mut fn_callers: Vec<usize> = index
                        .incoming(code_id)
                        .filter_map(|e| e.from)
                        .filter(|&caller| {
                            caller != code_id
                                && !is_openapi_def(caller)
                                && index.definitions[caller].kind != "file"
                                && !index.definitions[caller].test
                        })
                        .collect();
                    fn_callers.sort_by_key(|&id| (&index.definitions[id].location, id));
                    fn_callers.dedup();
                    for fn_id in fn_callers.into_iter().take(2) {
                        push_anchor(fn_id, 0.89 * scale);
                    }
                }
            }
        }
    }

    // 5. SQL tables/views <-> Prisma `@@map` <-> ORM / Rust (`sqlx`/`diesel`/`sea_orm`)
    //    data-layer anchoring for explicit `--graph` queries.
    if explicit_graph && route_handlers.is_empty() {
        let is_schema_table = |id: usize| {
            let def = &index.definitions[id];
            (matches!(def.kind.as_str(), "table" | "view")
                && index.grammar(&def.location.file) == Some(Grammar::Sql))
                || (matches!(def.kind.as_str(), "model" | "view")
                    && index.idl_language(&def.location.file) == Some(IdlLanguage::Prisma))
        };
        let mut table_seeds = BTreeMap::<usize, f64>::new();
        let mut push_table = |id: usize, score: f64| {
            if is_schema_table(id) {
                table_seeds
                    .entry(id)
                    .and_modify(|curr| {
                        if score > *curr {
                            *curr = score;
                        }
                    })
                    .or_insert(score);
            }
        };
        for hit in hits.iter().take(3) {
            if hit.score < top_score * 0.55 {
                continue;
            }
            let Some(id) = graph::hit_definition(index, hit) else {
                continue;
            };
            if is_schema_table(id) {
                push_table(id, hit.score);
                for edge in index.outgoing(id).chain(overlay.outgoing(id)) {
                    if edge.kind == Kind::Data && is_schema_table(edge.to) {
                        push_table(edge.to, hit.score * 0.98);
                    }
                }
                continue;
            }
            let def = &index.definitions[id];
            if def.kind == "file" || def.test {
                continue;
            }
            for edge in index.outgoing(id).chain(overlay.outgoing(id)) {
                if edge.kind == Kind::Data && is_schema_table(edge.to) {
                    push_table(edge.to, hit.score * 0.95);
                }
            }
        }
        for piece in question.split_whitespace() {
            let clean = piece.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '?' | '!' | '.' | ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
                )
            });
            if clean.len() >= 2
                && let Ok(id) = index.select(clean)
            {
                push_table(id, top_score);
                for edge in index.outgoing(id).chain(overlay.outgoing(id)) {
                    if edge.kind == Kind::Data && is_schema_table(edge.to) {
                        push_table(edge.to, top_score * 0.98);
                    }
                }
            }
        }
        let mut ranked_tables: Vec<(usize, f64)> = table_seeds.into_iter().collect();
        ranked_tables.sort_by(|&(a_id, a_score), &(b_id, b_score)| {
            let a_sql = index.grammar(&index.definitions[a_id].location.file) == Some(Grammar::Sql);
            let b_sql = index.grammar(&index.definitions[b_id].location.file) == Some(Grammar::Sql);
            b_sql
                .cmp(&a_sql)
                .then_with(|| b_score.total_cmp(&a_score))
                .then_with(|| {
                    index.definitions[a_id]
                        .location
                        .cmp(&index.definitions[b_id].location)
                })
                .then(a_id.cmp(&b_id))
        });
        for (table_id, table_score) in ranked_tables.into_iter().take(2) {
            let scale = (table_score / top_score).clamp(0.30, 1.0);
            push_anchor(table_id, 0.95 * scale);
            let mut data_users: Vec<usize> = index
                .incoming(table_id)
                .chain(overlay.incoming(table_id))
                .filter(|edge| edge.kind == Kind::Data)
                .filter_map(|edge| edge.from)
                .filter(|&caller| {
                    caller != table_id
                        && index.definitions[caller].kind != "file"
                        && !index.definitions[caller].test
                })
                .collect();
            data_users.sort_by_key(|&id| (&index.definitions[id].location, id));
            data_users.dedup();
            // Prefer distinct files so Rust repo, TS ORM, and Prisma model all surface together.
            let mut seen_files = HashSet::<&str>::new();
            let mut picked_users = Vec::<usize>::new();
            for &uid in &data_users {
                if seen_files.insert(index.definitions[uid].location.file.as_str()) {
                    picked_users.push(uid);
                    if picked_users.len() == 4 {
                        break;
                    }
                }
            }
            for uid in picked_users {
                push_anchor(uid, 0.92 * scale);
                let udef = &index.definitions[uid];
                // Also pull 1-hop callers of repo/ORM handlers & models (e.g. handler -> repo -> SQL table).
                if index.incoming(uid).count() <= 16
                    && index.idl_language(&udef.location.file) != Some(IdlLanguage::Prisma)
                {
                    let mut callers: Vec<usize> = index
                        .incoming(uid)
                        .filter(|e| is_call(e.kind) || e.kind == Kind::Reference)
                        .filter_map(|e| e.from)
                        .filter(|&c| {
                            c != uid
                                && c != table_id
                                && index.definitions[c].kind != "file"
                                && !index.definitions[c].test
                        })
                        .collect();
                    callers.sort_by_key(|&id| (&index.definitions[id].location, id));
                    callers.dedup();
                    for cid in callers.into_iter().take(1) {
                        push_anchor(cid, 0.90 * scale);
                    }
                }
            }
        }
    }

    // 6. Protobuf `google.api.http` RPC anchoring for explicit `--graph` queries.
    if explicit_graph && route_handlers.is_empty() && !overlay.proto_routes.is_empty() {
        let proto_rpc_set: HashSet<usize> =
            overlay.proto_routes.iter().map(|&(_, _, id)| id).collect();
        let mut rpc_seeds = Vec::<usize>::new();
        for hit in hits.iter().take(3) {
            if hit.score < top_score * 0.55 {
                continue;
            }
            if let Some(id) = graph::hit_definition(index, hit) {
                if proto_rpc_set.contains(&id) && !rpc_seeds.contains(&id) {
                    rpc_seeds.push(id);
                } else {
                    for edge in index.outgoing(id).chain(overlay.outgoing(id)) {
                        if proto_rpc_set.contains(&edge.to) && !rpc_seeds.contains(&edge.to) {
                            rpc_seeds.push(edge.to);
                        }
                    }
                }
            }
        }
        for rpc_id in rpc_seeds.into_iter().take(3) {
            push_anchor(rpc_id, 0.95);
            for edge in index.incoming(rpc_id).chain(overlay.incoming(rpc_id)) {
                if let Some(caller) = edge.from
                    && caller != rpc_id
                    && index.definitions[caller].kind != "file"
                    && !index.definitions[caller].test
                {
                    push_anchor(caller, 0.91);
                }
            }
            for edge in index.outgoing(rpc_id).chain(overlay.outgoing(rpc_id)) {
                if edge.to != rpc_id
                    && index.definitions[edge.to].kind != "file"
                    && !index.definitions[edge.to].test
                {
                    push_anchor(edge.to, 0.90);
                }
            }
        }
    }

    graph::trace_in_with_overlay(index, overlay, question, &trace_hits)
}

/// Merges ranked hits with extra code-symbol graph seeds (deduplicated by
/// `(file, start, end)`) so `--graph` traces the queried code subsystem cleanly
/// even when docs occupy slots in `ranking.hits` or `--limit` is small.
fn merge_graph_seeds(hits: &[Hit], extra: &[Hit]) -> Vec<Hit> {
    if extra.is_empty() {
        return hits.to_vec();
    }
    let mut merged = hits.to_vec();
    let mut seen = HashSet::<(&str, usize, usize)>::new();
    for hit in hits {
        if hit.source == Source::Code {
            seen.insert((
                hit.location.file.as_str(),
                hit.location.start,
                hit.location.end,
            ));
        }
    }
    for seed in extra {
        if seed.source == Source::Code
            && seen.insert((
                seed.location.file.as_str(),
                seed.location.start,
                seed.location.end,
            ))
        {
            merged.push(seed.clone());
        }
    }
    merged
}

fn rank_in(
    workspace: &Workspace,
    loaded: &store::Loaded,
    question: &Question,
    options: &Options,
    need_graph_seeds: bool,
) -> Result<(Ranking, Vec<Hit>)> {
    let mut groups = vec![
        loaded
            .source
            .iter()
            .map(|(segment, live)| Part { segment, live })
            .collect::<Vec<_>>(),
    ];
    if let Some((segment, live)) = &loaded.logs {
        groups.push(vec![Part { segment, live }]);
    }
    let scores = groups
        .iter()
        .map(|parts| score::score(parts, question))
        .collect::<Result<Vec<Scores>>>()?;
    let file = |candidate: &Candidate| {
        let segment = groups[candidate.group][candidate.part].segment;
        let row = segment.row(candidate.chunk);
        (&segment.files()[row.file as usize], row)
    };
    let compare = |left: &Candidate, right: &Candidate| {
        let (left_file, left_row) = file(left);
        let (right_file, right_row) = file(right);
        let segment = |candidate: &Candidate| groups[candidate.group][candidate.part].segment;
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left_file.cmp(right_file))
            .then(left_row.start.cmp(&right_row.start))
            .then(left_row.end.cmp(&right_row.end))
            .then_with(|| {
                segment(left)
                    .name(&left_row)
                    .cmp(segment(right).name(&right_row))
            })
            .then_with(|| {
                segment(left)
                    .kind(&left_row)
                    .cmp(segment(right).kind(&right_row))
            })
    };
    // Source files with the same contents give the same lines at the same
    // place, so one result stands for all of them, and they share the
    // two-per-file limit as one file.
    let digest = |candidate: &Candidate| {
        let digest = loaded.digest(file(candidate).0)?;
        (candidate.group == SOURCE).then_some(*digest)
    };
    let copy = |candidate: &Candidate| {
        let row = file(candidate).1;
        Some((digest(candidate)?, row.start, row.end))
    };
    let contents = |candidate: &Candidate| match digest(candidate) {
        Some(digest) => (Some(digest), ""),
        None => (None, file(candidate).0.as_str()),
    };
    let overlaps = |left: &Candidate, right: &Candidate| {
        let left_seg = groups[left.group][left.part].segment;
        let right_seg = groups[right.group][right.part].segment;
        let left_row = left_seg.row(left.chunk);
        let right_row = right_seg.row(right.chunk);
        if left_row.start <= right_row.end && right_row.start <= left_row.end {
            return true;
        }
        let adjacent = left_row.end.saturating_add(1) == right_row.start
            || right_row.end.saturating_add(1) == left_row.start;
        adjacent
            && left_seg.kind(&left_row) == "text"
            && right_seg.kind(&right_row) == "text"
            && left_seg.name(&left_row) == right_seg.name(&right_row)
    };
    let mut total = 0;
    let mut chosen = Vec::<Picked<Candidate>>::new();
    let mut graph_seeds = Vec::<Hit>::new();
    let mut logs = None;
    let docs_wanted = question.mentions_docs();
    let tests_wanted = question.mentions_tests();
    // Log scores use their own statistics, so logs are not ranked against
    // source. The few best log windows come first, because they were asked
    // for, and take no places from source results.
    for group in (0..scores.len()).rev() {
        let candidates = scores[group]
            .scored
            .iter()
            .map(|scored| Candidate {
                group,
                part: scored.part,
                chunk: scored.chunk,
                score: scored.score,
            })
            .collect::<Vec<_>>();
        total += candidates.len();
        if group != LOGS {
            if need_graph_seeds {
                let code_only: Vec<Candidate> = candidates
                    .iter()
                    .copied()
                    .filter(|candidate| {
                        let segment = groups[candidate.group][candidate.part].segment;
                        let row = segment.row(candidate.chunk);
                        row.class() == Class::Code
                            && (!row.test() || tests_wanted)
                            && segment.kind(&row) != "file"
                    })
                    .collect();
                let picked_seeds = score::select(code_only, 10, compare, contents, copy, overlaps);
                graph_seeds.extend(picked_seeds.into_iter().map(|picked| {
                    let candidate = picked.item;
                    let segment = groups[candidate.group][candidate.part].segment;
                    let row = segment.row(candidate.chunk);
                    let file_path = segment.files()[row.file as usize].clone();
                    let kind = if row.test() {
                        "test".to_owned()
                    } else {
                        segment.kind(&row).to_owned()
                    };
                    Hit {
                        source: Source::Code,
                        location: Location {
                            file: file_path,
                            start: row.start as usize,
                            end: row.end as usize,
                        },
                        run: None,
                        status: None,
                        kind,
                        name: segment.name(&row).to_owned(),
                        score: candidate.score,
                        lines: Vec::new(),
                        bytes: None,
                        same: Vec::new(),
                    }
                }));
            }
            if docs_wanted {
                chosen.extend(score::select(
                    candidates,
                    options.limit,
                    compare,
                    contents,
                    copy,
                    overlaps,
                ));
            } else {
                let is_doc = |candidate: &Candidate| {
                    let segment = groups[candidate.group][candidate.part].segment;
                    segment.row(candidate.chunk).class() == Class::Doc
                };
                let is_code = |candidate: &Candidate| {
                    let segment = groups[candidate.group][candidate.part].segment;
                    let row = segment.row(candidate.chunk);
                    row.class() == Class::Code && (!row.test() || tests_wanted)
                };
                chosen.extend(score::select_with_doc_cap(
                    candidates,
                    options.limit,
                    compare,
                    contents,
                    copy,
                    overlaps,
                    is_doc,
                    is_code,
                    |candidate| candidate.score,
                ));
            }
            continue;
        }
        let stream = |candidate: &Candidate| logs::parse_key(file(candidate).0).map(|key| key.1);
        let mut found = capture::Tally::default();
        let mut best_stderr: Option<Candidate> = None;
        let mut best_stdout: Option<Candidate> = None;
        for candidate in &candidates {
            let candidate_stream = stream(candidate);
            found.found(candidate_stream.unwrap_or(Stream::Stdout), 1);
            let slot = match candidate_stream {
                Some(Stream::Stderr) => &mut best_stderr,
                Some(Stream::Stdout) => &mut best_stdout,
                None => continue,
            };
            if slot.is_none_or(|current| compare(candidate, &current).is_lt()) {
                *slot = Some(*candidate);
            }
        }
        logs = Some(found);
        let limit = LOG_RESULTS.min(options.limit);
        let mut picked = score::select(candidates, limit, compare, contents, copy, |_, _| false);
        // A stream whose windows all rank below the other stream's still keeps
        // a place, such as the one stderr line that explains a failure under
        // pages of progress. It takes the place of the other stream's last and
        // is listed second, so a budget that leaves out the last windows still
        // shows both streams.
        for (missing, best) in [(Stream::Stderr, best_stderr), (Stream::Stdout, best_stdout)] {
            if picked.len() < 2
                || picked
                    .iter()
                    .any(|pick| stream(&pick.item) == Some(missing))
            {
                continue;
            }
            let Some(best) = best else {
                continue;
            };
            picked.pop();
            picked.insert(
                1,
                Picked {
                    item: best,
                    copies: Vec::new(),
                    merged: Vec::new(),
                },
            );
        }
        chosen.extend(picked);
    }
    let mut seen_snippets = HashMap::<String, (HashSet<usize>, HashSet<String>)>::new();
    let mut file_cache = FileCache {
        max_bytes: workspace.settings()?.max_file_bytes,
        texts: HashMap::new(),
    };
    let empty_nums = HashSet::new();
    let empty_texts = HashSet::new();
    let hits = chosen
        .iter()
        .map(|picked| {
            let candidate = &picked.item;
            let segment = groups[candidate.group][candidate.part].segment;
            let primary_file = file(candidate).0;
            let same_file_merged = picked
                .merged
                .iter()
                .filter(|other| {
                    other.group == candidate.group
                        && other.part == candidate.part
                        && file(other).0 == primary_file
                })
                .copied()
                .collect::<Vec<_>>();
            let idf = &scores[candidate.group].idf;
            let (excluded_numbers, excluded_texts) = seen_snippets
                .get(primary_file)
                .map_or((&empty_nums, &empty_texts), |(nums, texts)| (nums, texts));
            let mut hit = hit(
                workspace,
                segment,
                candidate,
                &same_file_merged,
                question,
                idf,
                excluded_numbers,
                excluded_texts,
                &mut file_cache,
            );
            if hit.run.is_none() {
                let entry = seen_snippets.entry(hit.location.file.clone()).or_default();
                for (number, text) in &hit.lines {
                    entry.0.insert(*number);
                    entry.1.insert(text.trim().to_owned());
                }
            }
            for copy in &picked.copies {
                let other = file(copy).0;
                if *other != hit.location.file && !hit.same.contains(other) {
                    hit.same.push(other.clone());
                }
            }
            hit
        })
        .collect();
    let mut matched = Vec::new();
    let mut unmatched = Vec::new();
    for word in &question.words {
        let found = word
            .terms
            .iter()
            .any(|&term| scores.iter().any(|scores| scores.df[term] > 0));
        if found {
            matched.push(word.text.clone());
        } else {
            unmatched.push(word.text.clone());
        }
    }
    Ok((
        Ranking {
            hits,
            total,
            matched,
            unmatched,
            truncated: question.truncated,
            justless: workspace.invocation(),
            logs,
        },
        graph_seeds,
    ))
}
/// Source text by file for a lookup's hits, read within `max_file_bytes` as the
/// index read it, so a file that grew since, or a named pipe, is not read whole.
struct FileCache<'s> {
    max_bytes: u64,
    texts: HashMap<&'s str, Option<String>>,
}

#[allow(clippy::too_many_arguments)]
fn hit<'s>(
    workspace: &Workspace,
    segment: &'s segment::Segment,
    candidate: &Candidate,
    merged: &[Candidate],
    question: &Question,
    idf: &[f64],
    excluded_numbers: &HashSet<usize>,
    excluded_texts: &HashSet<String>,
    file_cache: &mut FileCache<'s>,
) -> Hit {
    let row = segment.row(candidate.chunk);
    let class = row.class();
    let file = &segment.files()[row.file as usize];
    let (mut start, mut end) = (row.start as usize, row.end as usize);
    let kind = if row.test() {
        "test".to_owned()
    } else {
        segment.kind(&row).to_owned()
    };
    let mut hit = Hit {
        source: Source::from_class(class),
        location: Location {
            file: file.clone(),
            start,
            end,
        },
        run: None,
        status: None,
        kind,
        // A heading or section title that holds a secret gives way to the file name.
        name: match segment.name(&row) {
            name if class != Class::Log
                && (justless_core::redact::finds_secret(name)
                    || chunks::line_may_show_credential(name)) =>
            {
                file.rsplit('/').next().unwrap_or(file).to_owned()
            }
            name => name.to_owned(),
        },
        score: candidate.score,
        lines: Vec::new(),
        bytes: None,
        same: Vec::new(),
    };
    let owned_log_lines: Vec<String>;
    let (all_lines, candidates): (Vec<&str>, Vec<usize>) = if class == Class::Log {
        let Some((run, stream)) = logs::parse_key(file) else {
            return hit;
        };
        hit.location.file = run.to_owned();
        hit.run = Some((run.to_owned(), stream));
        let Ok((directory, record)) = capture::load(workspace, run) else {
            return hit;
        };
        hit.status = Some(record.status);
        owned_log_lines = logs::read_lines(&directory.join(stream.name()), end);
        hit.bytes = Some(
            owned_log_lines
                .iter()
                .skip(start - 1)
                .map(|line| line.len() + 1)
                .sum(),
        );
        (
            owned_log_lines.iter().map(String::as_str).collect(),
            (start..=end).collect(),
        )
    } else {
        let max_bytes = file_cache.max_bytes;
        let Some(text) = file_cache
            .texts
            .entry(file.as_str())
            .or_insert_with(|| {
                workspace.source_path(file).ok().and_then(|path| {
                    justless_core::text::read_regular_text_capped(&path, max_bytes).ok()
                })
            })
            .as_deref()
        else {
            return hit;
        };
        // Expand adjacent same-name plain-text continuations (from TEXT_WINDOW splits).
        if segment.kind(&row) == "text" {
            let mut changed = true;
            while changed {
                changed = false;
                for other in merged {
                    let other_row = segment.row(other.chunk);
                    let (os, oe) = (other_row.start as usize, other_row.end as usize);
                    if segment.kind(&other_row) == "text"
                        && segment.name(&other_row) == hit.name
                        && (oe + 1 == start || end + 1 == os)
                    {
                        let new_start = start.min(os);
                        let new_end = end.max(oe);
                        if (new_start, new_end) != (start, end) {
                            start = new_start;
                            end = new_end;
                            changed = true;
                        }
                    }
                }
            }
            hit.location.start = start;
            hit.location.end = end;
        }
        let others = segment.ranges()[row.file as usize]
            .clone()
            .filter(|&id| id != candidate.chunk)
            .map(|id| {
                let other = segment.row(id);
                (other.start as usize, other.end as usize)
            });
        let mut indexed =
            chunks::indexed_lines(class, (row.start as usize, row.end as usize), others);
        // Merge candidate lines from absorbed overlapping/adjacent chunks that
        // fall inside this hit's displayed span so one hit carries the best
        // evidence without duplicating lines.
        if !merged.is_empty() {
            for other in merged {
                let other_row = segment.row(other.chunk);
                let (os, oe) = (other_row.start as usize, other_row.end as usize);
                let other_others = segment.ranges()[other_row.file as usize]
                    .clone()
                    .filter(|&id| id != other.chunk)
                    .map(|id| {
                        let sibling = segment.row(id);
                        (sibling.start as usize, sibling.end as usize)
                    });
                for line in chunks::indexed_lines(other_row.class(), (os, oe), other_others) {
                    if (start..=end).contains(&line) {
                        indexed.push(line);
                    }
                }
            }
            indexed.sort_unstable();
            indexed.dedup();
        }
        hit.bytes = Some(
            text.split_inclusive('\n')
                .skip(start - 1)
                .take(end + 1 - start)
                .map(str::len)
                .sum(),
        );
        (text.lines().collect(), indexed)
    };
    // A workspace line the redactor would hide — a K8s Secret value line, PEM
    // private key, or config/build/HCL credential assignment — is never quoted,
    // matching the chunker's own mask. Log lines have already passed through the
    // project's own redactor.
    let masked = if class == Class::Log {
        Vec::new()
    } else {
        chunks::sensitive_lines(file, &all_lines)
    };
    let lines = candidates
        .iter()
        .filter_map(|&number| Some((number, *all_lines.get(number.checked_sub(1)?)?)))
        .filter(|&(number, _)| class == Class::Log || masked.get(number - 1) != Some(&true))
        .collect::<Vec<_>>();
    // Words the header already shows count as shown.
    let header = format!("{} {} {}", hit.location.file, hit.kind, hit.name);
    hit.lines = snippet::lines_excluding(
        &lines,
        question,
        idf,
        &header,
        excluded_numbers,
        excluded_texts,
    );
    if hit.lines.is_empty() {
        let declaration = row.declaration as usize;
        let non_blank = |number: usize| {
            all_lines
                .get(number.saturating_sub(1))
                .is_some_and(|line| !line.trim().is_empty())
        };
        let fallback = if class == Class::Code
            && candidates.contains(&declaration)
            && non_blank(declaration)
            && !excluded_numbers.contains(&declaration)
            && lines.iter().any(|(number, _)| *number == declaration)
        {
            Some(declaration)
        } else {
            lines
                .iter()
                .find(|(number, line)| {
                    !line.trim().is_empty() && !excluded_numbers.contains(number)
                })
                .or_else(|| lines.iter().find(|(_, line)| !line.trim().is_empty()))
                .map(|(number, _)| *number)
        };
        hit.lines.extend(
            fallback.and_then(|number| Some((number, snippet::plain(all_lines.get(number - 1)?)))),
        );
    }
    hit
}

fn quoted(file: &str) -> String {
    justless_core::workspace::shell_path(file)
}

/// The command that opens the top result: its exact bytes when the whole
/// result fits `budget`, because `expand` and `log` have no budget of their
/// own. Otherwise a budgeted excerpt around its best lines, or for a log just
/// the lines shown. `justless` starts it, so it reaches the same workspace.
fn next(hit: &Hit, budget: usize, justless: &Invocation) -> String {
    let Location { file, start, end } = &hit.location;
    let fits = hit.bytes.is_some_and(|bytes| bytes <= budget);
    if let Some((run, stream)) = &hit.run {
        let (from, to) = match (hit.lines.first(), hit.lines.last()) {
            (Some((first, _)), Some((last, _))) if !fits => (*first, *last),
            _ => (*start, *end),
        };
        return format!(
            "{} log {run} --stream {} --from {from} --to {to}",
            justless.command,
            stream.name()
        );
    }
    if fits {
        return format!("{} expand {} L{start}-{end}", justless.files, quoted(file));
    }
    let first = hit.lines.first().map_or(*start, |(line, _)| *line);
    let from = (*start).max(first.saturating_sub(3));
    let to = (*end).min(from + EXCERPT_LINES - 1);
    format!(
        "{} code {} --from {from} --to {to}",
        justless.command,
        quoted(file)
    )
}

/// Shortens a consecutive same-file path to `…/<basename>` when its directory
/// prefix is longer than `…`, freeing bytes for evidence while keeping the
/// filename and line range unambiguous.
fn compact_continuation_path(file: &str) -> String {
    if let Some((dir, name)) = file.rsplit_once('/')
        && dir.len() > "…".len()
    {
        return format!("…/{name}");
    }
    file.to_owned()
}

fn format_location(file: &str, start: usize, end: usize) -> String {
    if start == end {
        format!("{file}:{start}")
    } else {
        format!("{file}:{start}-{end}")
    }
}

/// Renders every hit in rank order, tightening repeated same-file path prefixes,
/// repeated `same in` copy annotations, and repeated log exit statuses across
/// grouped consecutive hits.
fn render_blocks(hits: &[Hit]) -> Vec<String> {
    hits.iter()
        .enumerate()
        .map(|(index, hit)| {
            let previous = index.checked_sub(1).map(|prev| &hits[prev]);
            let mut block = match &hit.run {
                Some((run, stream)) => {
                    let repeat_run = previous.is_some_and(|prev| {
                        prev.run
                            .as_ref()
                            .is_some_and(|(prev_run, _)| prev_run == run)
                            && prev.status == hit.status
                    });
                    let status = if repeat_run {
                        String::new()
                    } else {
                        hit.status
                            .map(|status| format!(" · exit {status}"))
                            .unwrap_or_default()
                    };
                    format!(
                        "{run} {}:{}-{} log {}{status}\n",
                        stream.name(),
                        hit.location.start,
                        hit.location.end,
                        hit.name
                    )
                }
                None => {
                    let same_as_prev = previous.is_some_and(|prev| {
                        prev.run.is_none() && prev.location.file == hit.location.file
                    });
                    let display_file = if same_as_prev {
                        compact_continuation_path(&hit.location.file)
                    } else {
                        hit.location.file.clone()
                    };
                    let same_already_shown = !hit.same.is_empty()
                        && hits[..index].iter().any(|prev| {
                            prev.run.is_none()
                                && prev.location.file == hit.location.file
                                && prev.same == hit.same
                        });
                    let same = if same_already_shown {
                        String::new()
                    } else {
                        match hit.same.as_slice() {
                            [] => String::new(),
                            [one] => format!(" · same in {one}"),
                            [first, rest @ ..] => {
                                format!(" · same in {first} +{} more", rest.len())
                            }
                        }
                    };
                    let location =
                        format_location(&display_file, hit.location.start, hit.location.end);
                    format!("{location} {} {}{same}\n", hit.kind, hit.name)
                }
            };
            for (line, text) in &hit.lines {
                let _ = writeln!(block, "  {line} | {text}");
            }
            block
        })
        .collect()
}

fn words(words: &[String], limit: usize) -> String {
    chunks::clip(&words.join(", "), limit)
}

/// The matching log windows per stream, with those among the first `shown`
/// results counted as shown.
fn log_windows(ranking: &Ranking, shown: usize) -> Option<capture::Tally> {
    let mut tally = ranking.logs?;
    for hit in &ranking.hits[..shown.min(ranking.hits.len())] {
        if let Some((_, stream)) = &hit.run {
            tally.show(*stream);
        }
    }
    Some(tally)
}

fn counts(ranking: &Ranking, shown: usize, limit: Option<usize>) -> String {
    let mut line = String::with_capacity(96);
    let _ = write!(line, "{shown} of {} ranked", ranking.total);
    if let Some(limit) = limit {
        let _ = write!(line, " · matched {}", words(&ranking.matched, limit));
        if !ranking.unmatched.is_empty() {
            let _ = write!(line, " · no match {}", words(&ranking.unmatched, limit));
        }
    }
    if ranking.truncated {
        let _ = write!(line, " · first {} terms used", tokens::MAX_TERMS);
    }
    // Log windows the three places left out are counted per stream. The clause
    // is there whatever the budget shows, so the footer it reserves fits. More
    // `--limit` adds no log windows, so the full form names the search that
    // lists every matching line.
    let ranked = ranking.hits.iter().filter(|hit| hit.run.is_some()).count();
    if let Some(windows) = log_windows(ranking, shown).filter(|tally| tally.total() > ranked) {
        let _ = write!(line, " · log windows {windows}");
        if limit.is_some() {
            line.push_str(" (justless history TEXT lists every matching line)");
        }
    }
    line.push('\n');
    line
}

#[cfg(test)]
fn render_text(ranking: &Ranking, budget: usize) -> String {
    render_text_with_graph(ranking, None, false, budget).0
}

/// The text page, and how many of the ranked results it shows.
fn render_text_with_graph(
    ranking: &Ranking,
    graph_paths: Option<&[graph::GraphPath]>,
    explicit_graph: bool,
    budget: usize,
) -> (String, usize) {
    if ranking.hits.is_empty() {
        let mut limit = MAX_WORDS;
        loop {
            let line = format!(
                "No ranked matches for: {}. Use {} find TEXT for exact text.\n",
                words(&ranking.unmatched, limit),
                ranking.justless.command
            );
            if line.len() <= budget || limit <= 8 {
                return (line, 0);
            }
            limit -= 8;
        }
    }
    let blocks = render_blocks(&ranking.hits);
    let next = format!(
        "Next: {}\n",
        next(&ranking.hits[0], budget, &ranking.justless)
    );
    let all = counts(ranking, blocks.len(), Some(MAX_WORDS));
    let full_graph = graph_paths
        .map(|paths| graph::render_section(paths, explicit_graph, usize::MAX))
        .unwrap_or_default();
    if blocks.iter().map(String::len).sum::<usize>() + full_graph.len() + all.len() + next.len()
        <= budget
    {
        return (blocks.concat() + &full_graph + &all + &next, blocks.len());
    }
    // Reserve the footer, then add whole results in rank order while they
    // fit. A footer too large for the budget shortens its word lists first,
    // then drops the closing command.
    let shown = ranking.hits.len();
    let mut limit = Some(MAX_WORDS);
    let mut next = Some(next);
    let footer = |limit, next: &Option<String>| {
        counts(ranking, shown, limit).len() + MARKER.len() + next.as_ref().map_or(0, String::len)
    };
    while footer(limit, &next) > budget && limit.is_some() {
        limit = limit.filter(|&words| words > 16).map(|words| words - 8);
    }
    if footer(limit, &next) > budget {
        next = None;
    }
    let footer_bytes = footer(limit, &next);
    let available = budget.saturating_sub(footer_bytes);
    // When graph paths are active, reserve enough room for at least the first
    // connecting path (or up to ~45% of available body bytes) whenever it fits
    // alongside the top excerpt, so both key excerpts and the chain appear.
    let mut graph_block = if let Some(paths) = graph_paths {
        let top_block = blocks.first().map_or(0, String::len);
        let graph_cap = if top_block < available {
            let share = available * 45 / 100;
            let min_first = graph::first_path_bytes(paths, explicit_graph);
            share.max(min_first).min(available - top_block)
        } else {
            0
        };
        graph::render_section(paths, explicit_graph, graph_cap)
    } else {
        String::new()
    };
    let mut used = footer_bytes + graph_block.len();
    let mut shown = 0;
    for block in &blocks {
        if used + block.len() > budget {
            break;
        }
        used += block.len();
        shown += 1;
    }
    // If all blocks fit with spare room left, give the leftover bytes back to
    // graph paths so extra connecting chains can appear.
    if let Some(paths) = graph_paths
        && !full_graph.is_empty()
        && graph_block.len() < full_graph.len()
    {
        let blocks_bytes: usize = blocks[..shown].iter().map(String::len).sum();
        let spare = available.saturating_sub(blocks_bytes);
        if spare > graph_block.len() {
            graph_block = graph::render_section(paths, explicit_graph, spare);
        }
    }
    if shown == 0
        && let Some(output) = squeezed(ranking, &blocks[0], next.as_deref(), budget)
    {
        return (output, 1);
    }
    if shown == 0 {
        next = None;
        graph_block.clear();
    }
    let mut output = blocks[..shown].concat();
    output.push_str(&graph_block);
    output.push_str(&counts(ranking, shown, limit));
    output.push_str(MARKER);
    output.push_str(next.as_deref().unwrap_or_default());
    (output, shown)
}

/// The top result alone, for a budget too small to show it beside the word
/// lists and the closing command. They give way to it and come back only
/// while they still fit. A result too large on its own keeps just its header.
fn squeezed(ranking: &Ranking, top: &str, next: Option<&str>, budget: usize) -> Option<String> {
    let bare = counts(ranking, 1, None);
    let fixed = bare.len() + MARKER.len();
    let header = &top[..top.find('\n').map_or(top.len(), |at| at + 1)];
    let top = [top, header]
        .into_iter()
        .find(|top| fixed + top.len() <= budget)?;
    let mut used = fixed + top.len();
    let next = next.filter(|next| used + next.len() <= budget);
    used += next.map_or(0, str::len);
    let mut limit = MAX_WORDS;
    let counts = loop {
        let line = counts(ranking, 1, Some(limit));
        if used - bare.len() + line.len() <= budget {
            break line;
        }
        if limit <= 16 {
            break bare;
        }
        limit -= 8;
    };
    Some(format!("{top}{counts}{MARKER}{}", next.unwrap_or_default()))
}

fn result_json(hit: &Hit) -> Value {
    let lines = hit
        .lines
        .iter()
        .map(|(line, text)| json!({"line": line, "text": text}))
        .collect::<Vec<_>>();
    let score = (hit.score * 1000.0).round() / 1000.0;
    let mut result = json!({"source": hit.source.name()});
    match &hit.run {
        Some((run, stream)) => {
            result["run"] = json!(run);
            result["stream"] = json!(stream.name());
            result["status"] = json!(hit.status);
        }
        None => result["file"] = json!(hit.location.file),
    }
    result["start"] = json!(hit.location.start);
    result["end"] = json!(hit.location.end);
    result["kind"] = json!(hit.kind);
    result["name"] = json!(hit.name);
    result["score"] = json!(score);
    result["lines"] = json!(lines);
    if !hit.same.is_empty() {
        result["same"] = json!(hit.same);
    }
    result
}

/// The words that fit in `limit` bytes when joined, and how many did not.
fn cut(words: &[String], limit: usize) -> (&[String], usize) {
    let mut used = 0;
    let kept = words
        .iter()
        .take_while(|word| {
            used += word.len() + 2;
            used <= limit.saturating_add(2)
        })
        .count();
    (&words[..kept], words.len() - kept)
}

#[cfg(test)]
fn render_json(question: &str, ranking: &Ranking, budget: usize) -> Result<String> {
    Ok(render_json_with_graph(question, ranking, None, budget)?.0)
}

/// The JSON page, and how many of the ranked results it shows.
fn render_json_with_graph(
    question: &str,
    ranking: &Ranking,
    graph_paths: Option<&[graph::GraphPath]>,
    budget: usize,
) -> Result<(String, usize)> {
    let results = ranking
        .hits
        .iter()
        .map(|hit| serde_json::to_string(&result_json(hit)))
        .collect::<serde_json::Result<Vec<_>>>()?;
    let path_values: Option<Vec<Value>> =
        graph_paths.map(|paths| paths.iter().map(graph::path_json).collect());
    // `limit` bounds the echoed question and each word list, in bytes.
    let envelope = |kept: usize, kept_paths: usize, limit: usize| {
        let (matched, more) = cut(&ranking.matched, limit);
        let (unmatched, less) = cut(&ranking.unmatched, limit);
        let mut value = json!({
            "query": chunks::clip(question, limit),
            "matched": matched,
            "unmatched": unmatched,
        });
        if more + less > 0 {
            value["words_omitted"] = json!(more + less);
        }
        value["total"] = json!(ranking.total);
        value["omitted"] = json!(ranking.hits.len() - kept);
        if let Some(windows) = log_windows(ranking, kept) {
            let stream = |stream: Stream| {
                let (shown, total) = windows.of(stream);
                json!({"total": total, "shown": shown})
            };
            value["logs"] = json!({
                "total": windows.total(),
                "omitted": windows.total() - windows.shown(),
                "stdout": stream(Stream::Stdout),
                "stderr": stream(Stream::Stderr),
            });
        }
        value["next"] = json!(ranking.hits.first().filter(|_| kept > 0).map(|hit| next(
            hit,
            budget,
            &ranking.justless
        )));
        if let Some(paths) = &path_values {
            value["graph_paths"] = Value::Array(paths[..kept_paths].to_vec());
        }
        value["results"] = json!([]);
        value.to_string()
    };
    let size = |base: &str, kept: usize| {
        base.len()
            + results[..kept].iter().map(String::len).sum::<usize>()
            + kept.saturating_sub(1)
            + 1
    };
    let fits = |kept: usize, kept_paths: usize, limit: usize| {
        let base = envelope(kept, kept_paths, limit);
        (size(&base, kept) <= budget).then_some((kept, base))
    };
    // Shorter lists, down to none, for the budgets too small for them.
    let limits = || std::iter::successors(Some(MAX_WORDS), |limit| limit.checked_sub(8));
    let total_paths = path_values.as_ref().map_or(0, Vec::len);
    // Prefer fitting results alongside graph paths when graph tracing is active,
    // gracefully shedding trailing paths or results under tight budgets.
    let (kept, base) = if total_paths == 0 {
        (1..=results.len())
            .rev()
            .find_map(|kept| fits(kept, 0, usize::MAX))
            .or_else(|| {
                (!results.is_empty())
                    .then(|| limits().find_map(|limit| fits(1, 0, limit)))
                    .flatten()
            })
            .or_else(|| fits(0, 0, usize::MAX))
            .or_else(|| limits().find_map(|limit| fits(0, 0, limit)))
            .unwrap_or_else(|| (0, envelope(0, 0, 0)))
    } else {
        // First try keeping all paths with as many results as fit, then fewer paths.
        let mut chosen = None;
        'outer: for kept_paths in (1..=total_paths).rev() {
            for kept in (1..=results.len()).rev() {
                if let Some(found) = fits(kept, kept_paths, usize::MAX) {
                    chosen = Some(found);
                    break 'outer;
                }
            }
        }
        chosen
            .or_else(|| {
                (1..=results.len())
                    .rev()
                    .find_map(|kept| fits(kept, 0, usize::MAX))
            })
            .or_else(|| {
                (!results.is_empty())
                    .then(|| limits().find_map(|limit| fits(1, 0, limit)))
                    .flatten()
            })
            .or_else(|| fits(0, 0, usize::MAX))
            .or_else(|| limits().find_map(|limit| fits(0, 0, limit)))
            .unwrap_or_else(|| (0, envelope(0, 0, 0)))
    };
    let body = format!("[{}]", results[..kept].join(","));
    let base = base
        .strip_suffix("[]}")
        .expect("results come last in the envelope");
    Ok((format!("{base}{body}}}\n"), kept))
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let question = matches
        .values_of("question")
        .unwrap_or_default()
        .collect::<Vec<_>>()
        .join(" ");
    let limit = justless_core::cli_args::read_num(matches, "limit", 1)?;
    let budget = justless_core::cli_args::context_budget(workspace, matches)?;
    let options = Options {
        limit,
        logs: matches.is_present("logs"),
    };
    let explicit_graph = matches.is_present("graph");
    let want_graph = explicit_graph || graph::is_relational_question(&question);
    let RankedLookup {
        ranking,
        index: cached_index,
        overlay: cached_overlay,
        route_handlers,
        graph_seeds,
    } = rank_with_routes_and_seeds(workspace, &question, &options, want_graph)?;
    let graph_paths = if want_graph {
        let seed_hits = merge_graph_seeds(&ranking.hits, &graph_seeds);
        if cached_index.is_none() && route_handlers.is_empty() && !explicit_graph {
            Some(graph::trace(workspace, &question, &seed_hits)?)
        } else {
            let index = match cached_index {
                Some(index) => index,
                None => Index::open(workspace)?,
            };
            let overlay = match cached_overlay {
                Some(overlay) => overlay,
                None => graph::GraphOverlay::build(workspace, &index),
            };
            Some(trace_for_lookup_with_overlay(
                &index,
                &overlay,
                &question,
                &seed_hits,
                &route_handlers,
                explicit_graph,
            ))
        }
    } else {
        None
    };
    let json = matches.is_present("json");
    let (output, shown) = if json {
        render_json_with_graph(&question, &ranking, graph_paths.as_deref(), budget)?
    } else {
        render_text_with_graph(&ranking, graph_paths.as_deref(), explicit_graph, budget)
    };
    io::stdout().lock().write_all(output.as_bytes())?;
    note_log_windows(workspace, &ranking, &output, json);
    // The source files of the results shown; log windows count as retrievals.
    justless_state::history::record_graph_files(
        workspace,
        "lookup",
        output.len() as u64,
        ranking.hits[..shown]
            .iter()
            .filter(|hit| hit.run.is_none() && hit.source != Source::Log)
            .map(|hit| hit.location.file.as_str()),
    );
    Ok(())
}

/// Records the log windows that `output` shows as retrievals of their runs, so
/// `stats` subtracts them from the runs' savings. A window cut down to its
/// header counts as the header.
fn note_log_windows(workspace: &Workspace, ranking: &Ranking, output: &str, json: bool) {
    if !ranking.hits.iter().any(|hit| hit.run.is_some()) {
        return;
    }
    let mut printed = std::collections::BTreeMap::<String, u64>::new();
    let mut charge = |hit: &Hit, bytes: usize| {
        if let Some((run, _)) = &hit.run {
            *printed.entry(run.clone()).or_default() += bytes as u64;
        }
    };
    if json {
        if let Ok(value) = serde_json::from_str::<Value>(output)
            && let Some(results) = value["results"].as_array()
        {
            for (hit, result) in ranking.hits.iter().zip(results) {
                charge(hit, result.to_string().len());
            }
        }
    } else {
        let mut rest = output;
        let blocks = render_blocks(&ranking.hits);
        for (hit, full) in ranking.hits.iter().zip(&blocks) {
            let header = full.split_inclusive('\n').next().unwrap_or_default();
            if let Some(next) = rest.strip_prefix(full.as_str()) {
                charge(hit, full.len());
                rest = next;
            } else {
                if rest.starts_with(header) {
                    charge(hit, header.len());
                }
                break;
            }
        }
    }
    justless_state::history::excerpts(workspace, &printed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn hit(file: &str, start: usize, end: usize, lines: &[(usize, &str)]) -> Hit {
        Hit {
            source: Source::Code,
            location: Location {
                file: file.into(),
                start,
                end,
            },
            run: None,
            status: None,
            kind: "function".into(),
            name: "retry".into(),
            score: 1.23456,
            lines: lines
                .iter()
                .map(|(line, text)| (*line, (*text).to_owned()))
                .collect(),
            bytes: Some((end + 1 - start) * 20),
            same: Vec::new(),
        }
    }

    fn ranking(hits: Vec<Hit>) -> Ranking {
        Ranking {
            total: hits.len() + 3,
            hits,
            matched: vec!["retries".into()],
            unmatched: vec!["configured".into()],
            truncated: false,
            justless: Invocation::plain(),
            logs: None,
        }
    }

    #[test]
    fn next_offers_expand_only_when_the_whole_result_fits() {
        assert_eq!(
            next(&hit("src/a b.rs", 5, 84, &[]), 2400, &Invocation::plain()),
            "justless expand 'src/a b.rs' L5-84"
        );
        // A few long lines are too large for the budget.
        let mut long = hit("src/a.rs", 5, 15, &[(10, "x")]);
        long.bytes = Some(3659);
        assert_eq!(
            next(&long, 2400, &Invocation::plain()),
            "justless code src/a.rs --from 7 --to 15"
        );
        assert_eq!(
            next(&long, 4000, &Invocation::plain()),
            "justless expand src/a.rs L5-15"
        );
        long.bytes = None;
        assert_eq!(
            next(&long, 100_000, &Invocation::plain()),
            "justless code src/a.rs --from 7 --to 15"
        );
        assert_eq!(
            next(
                &hit("src/a.rs", 5, 300, &[(6, "x")]),
                2400,
                &Invocation::plain()
            ),
            "justless code src/a.rs --from 5 --to 44"
        );
        let mut log = hit("run-1", 1, 40, &[(7, "x"), (9, "y")]);
        log.run = Some(("run-1".into(), Stream::Stderr));
        assert_eq!(
            next(&log, 2400, &Invocation::plain()),
            "justless log run-1 --stream stderr --from 1 --to 40"
        );
        assert_eq!(
            next(&log, 500, &Invocation::plain()),
            "justless log run-1 --stream stderr --from 7 --to 9"
        );
    }

    #[test]
    fn text_output_keeps_whole_results_within_the_budget() {
        let hits = (0..5)
            .map(|index| {
                hit(
                    "src/retry.rs",
                    index * 10 + 1,
                    index * 10 + 5,
                    &[(index * 10 + 2, "let retries = 3;")],
                )
            })
            .collect();
        let ranking = ranking(hits);
        let full = render_text(&ranking, 100_000);
        assert!(
            full.ends_with("Next: justless expand src/retry.rs L1-5\n"),
            "{full}"
        );
        assert!(full.contains("5 of 8 ranked · matched retries · no match configured\n"));
        for budget in 128..full.len() {
            let output = render_text(&ranking, budget);
            assert!(output.len() <= budget, "{budget}: {output}");
            assert!(output.contains(MARKER), "{output}");
            // The top result always shows, before the word lists and Next.
            assert!(
                output.starts_with("src/retry.rs:1-5 function retry\n  2 | let retries = 3;\n"),
                "{budget}: {output}"
            );
        }
        assert_eq!(render_text(&ranking, full.len()), full);
        assert_eq!(
            render_text(&ranking, 128),
            "src/retry.rs:1-5 function retry\n  2 | let retries = 3;\n1 of 8 ranked\n[context budget reached]\n"
        );
        assert_eq!(
            render_text(&ranking, 200),
            "src/retry.rs:1-5 function retry\n  2 | let retries = 3;\n1 of 8 ranked · matched retries · no match configured\n[context budget reached]\nNext: justless expand src/retry.rs L1-5\n"
        );
        // A top result too large for the budget keeps its header.
        let long = "x".repeat(150);
        let ranking = self::ranking(vec![hit("src/retry.rs", 1, 5, &[(2, &long)])]);
        assert_eq!(
            render_text(&ranking, 128),
            "src/retry.rs:1-5 function retry\n1 of 4 ranked\n[context budget reached]\nNext: justless expand src/retry.rs L1-5\n"
        );
    }

    #[test]
    fn json_drops_trailing_results_for_the_budget() {
        let hits = (0..4)
            .map(|index| {
                hit(
                    "src/retry.rs",
                    index + 1,
                    index + 1,
                    &[(index + 1, "retry")],
                )
            })
            .collect();
        let ranking = ranking(hits);
        let full = render_json("retries", &ranking, 100_000).unwrap();
        let value: Value = serde_json::from_str(&full).unwrap();
        assert_eq!(value["omitted"], 0);
        assert_eq!(value["results"].as_array().unwrap().len(), 4);
        assert_eq!(value["results"][0]["score"], json!(1.235));
        assert_eq!(value["next"], "justless expand src/retry.rs L1-1");
        let small = render_json("retries", &ranking, full.len() - 1).unwrap();
        assert!(small.len() < full.len());
        let value: Value = serde_json::from_str(&small).unwrap();
        assert_eq!(value["omitted"], 1);
        let none = render_json("retries", &ranking, 128).unwrap();
        let value: Value = serde_json::from_str(&none).unwrap();
        assert_eq!(value["omitted"], 4);
        assert_eq!(value["next"], Value::Null);
        assert_eq!(value["total"], 7);
        assert!(value.get("words_omitted").is_none());
        for budget in 128..full.len() {
            let output = render_json("retries", &ranking, budget).unwrap();
            assert!(output.len() <= budget, "{budget}: {output}");
            serde_json::from_str::<Value>(&output).unwrap();
        }
    }

    #[test]
    fn json_shortens_the_question_and_word_lists_last() {
        let words = (0..40)
            .map(|index| format!("missingword{index}"))
            .collect::<Vec<_>>();
        let question = words.join(" ");
        let mut ranking = ranking(vec![hit("src/retry.rs", 1, 1, &[(1, "retry")])]);
        ranking.unmatched = words;
        let full = render_json(&question, &ranking, 100_000).unwrap();
        for budget in 128..full.len() {
            let output = render_json(&question, &ranking, budget).unwrap();
            assert!(output.len() <= budget, "{budget}: {output}");
            serde_json::from_str::<Value>(&output).unwrap();
        }
        let value: Value =
            serde_json::from_str(&render_json(&question, &ranking, 128).unwrap()).unwrap();
        assert!(value["words_omitted"].as_u64().unwrap() > 30, "{value}");
        assert!(value["query"].as_str().unwrap().ends_with('…'), "{value}");
        // The top result is kept before the full word lists.
        let value: Value =
            serde_json::from_str(&render_json(&question, &ranking, 600).unwrap()).unwrap();
        assert_eq!(value["results"].as_array().unwrap().len(), 1, "{value}");
        assert!(value["words_omitted"].as_u64().unwrap() > 0, "{value}");
    }

    #[test]
    fn counts_clip_word_lists_and_note_dropped_terms() {
        let mut ranking = ranking(vec![hit("src/a.rs", 1, 2, &[])]);
        ranking.unmatched = (0..40).map(|index| format!("missing{index}")).collect();
        ranking.truncated = true;
        let line = counts(&ranking, 1, Some(MAX_WORDS));
        let unmatched = line
            .split(" · no match ")
            .nth(1)
            .unwrap()
            .split(" · ")
            .next()
            .unwrap();
        assert!(
            unmatched.len() <= MAX_WORDS && unmatched.ends_with('…'),
            "{line}"
        );
        assert!(line.ends_with(" · first 64 terms used\n"), "{line}");
        let output = render_text(&ranking, 128);
        assert!(output.len() <= 128, "{output}");
        assert!(output.contains(MARKER), "{output}");
        let empty = Ranking {
            hits: Vec::new(),
            total: 0,
            matched: Vec::new(),
            unmatched: (0..40).map(|index| format!("missing{index}")).collect(),
            truncated: false,
            justless: Invocation::plain(),
            logs: None,
        };
        let output = render_text(&empty, 128);
        assert!(output.len() <= 128, "{output}");
        assert!(
            output.starts_with("No ranked matches for: missing0, "),
            "{output}"
        );
    }

    #[test]
    fn next_starts_with_the_workspace_invocation() {
        let justless = Invocation {
            command: "justless --root /w".into(),
            files: "justless --root /w".into(),
        };
        assert_eq!(
            next(&hit("src/a.rs", 5, 15, &[]), 2400, &justless),
            "justless --root /w expand src/a.rs L5-15"
        );
        // From a subdirectory only `expand` needs the root.
        let below = Invocation {
            command: "justless".into(),
            files: "justless --root /w".into(),
        };
        assert_eq!(
            next(&hit("src/a.rs", 5, 300, &[(6, "x")]), 2400, &below),
            "justless code src/a.rs --from 5 --to 44"
        );
        assert_eq!(
            next(&hit("src/a.rs", 5, 15, &[]), 2400, &below),
            "justless --root /w expand src/a.rs L5-15"
        );
        let mut log = hit("run-1", 1, 40, &[(7, "x")]);
        log.run = Some(("run-1".into(), Stream::Stdout));
        assert_eq!(
            next(&log, 2400, &justless),
            "justless --root /w log run-1 --stream stdout --from 1 --to 40"
        );
        let mut empty = ranking(Vec::new());
        empty.justless = justless;
        let output = render_text(&empty, 2400);
        assert!(
            output.contains("Use justless --root /w find TEXT"),
            "{output}"
        );
    }

    #[test]
    fn log_windows_left_out_are_counted_per_stream_within_the_budget() {
        let log = |stream: Stream, start: usize| {
            let mut hit = hit(
                "run-Ab12",
                start,
                start + 39,
                &[(start, "order-42 progress")],
            );
            hit.source = Source::Log;
            hit.run = Some(("run-Ab12".into(), stream));
            hit
        };
        let mut found = capture::Tally::default();
        found.found(Stream::Stdout, 4);
        found.found(Stream::Stderr, 1);
        let mut ranking = ranking(vec![
            log(Stream::Stdout, 1),
            log(Stream::Stdout, 41),
            log(Stream::Stderr, 1),
            hit("src/a.rs", 5, 9, &[(6, "x")]),
        ]);
        ranking.logs = Some(found);
        let full = render_text(&ranking, 100_000);
        assert!(
            full.contains(
                " · log windows stdout 2 of 4, stderr 1 of 1 (justless history TEXT lists every matching line)\n"
            ),
            "{full}"
        );
        for budget in (128..full.len()).step_by(3) {
            let output = render_text(&ranking, budget);
            assert!(output.len() <= budget, "{budget}: {output}");
            assert!(output.contains(" · log windows stdout "), "{output}");
        }
        let value: Value =
            serde_json::from_str(&render_json("order-42", &ranking, 100_000).unwrap()).unwrap();
        assert_eq!(
            value["logs"],
            json!({"total": 5, "omitted": 2, "stdout": {"total": 4, "shown": 2}, "stderr": {"total": 1, "shown": 1}})
        );
        // When every window is shown, the text adds nothing.
        found = capture::Tally::default();
        found.found(Stream::Stdout, 2);
        found.found(Stream::Stderr, 1);
        ranking.logs = Some(found);
        assert!(!render_text(&ranking, 100_000).contains("log windows"));
    }

    #[test]
    fn consecutive_same_file_hits_compact_headers_and_save_bytes() {
        let path = "packages/billing/src/services/retry/policy_manager.rs";
        let mut first = hit(path, 10, 25, &[(10, "pub struct RetryPolicy {")]);
        first.kind = "struct".into();
        first.name = "RetryPolicy".into();
        first.same = vec!["vendor/billing/policy_manager.rs".into()];

        let mut second = hit(path, 40, 55, &[(42, "pub fn delay(&self) -> u64 {")]);
        second.kind = "method".into();
        second.name = "RetryPolicy::delay".into();
        second.same = vec!["vendor/billing/policy_manager.rs".into()];

        let ranking = ranking(vec![first, second]);
        let rendered = render_text(&ranking, 100_000);
        // First hit has full path and `same in`, second compacts directory and drops duplicate `same in`.
        assert!(rendered.contains(&format!(
            "{path}:10-25 struct RetryPolicy · same in vendor/billing/policy_manager.rs\n"
        )));
        assert!(rendered.contains("…/policy_manager.rs:40-55 method RetryPolicy::delay\n"));
        assert_eq!(rendered.matches("same in ").count(), 1, "{rendered}");
        assert!(rendered.ends_with(&format!("Next: justless expand {path} L10-25\n")));

        // Measure savings vs uncompacted repetition: 33 bytes of dir + 44 bytes of ` · same in ...` = 77 bytes saved.
        let naive_second_header = format!(
            "{path}:40-55 method RetryPolicy::delay · same in vendor/billing/policy_manager.rs\n"
        );
        let compact_second_header = "…/policy_manager.rs:40-55 method RetryPolicy::delay\n";
        assert!(
            naive_second_header.len() - compact_second_header.len() >= 70,
            "expected >= 70 bytes saved on second header"
        );

        // Consecutive log hits from the same run drop repeated ` · exit N`.
        let mut log1 = hit("run-1", 1, 40, &[(3, "error one")]);
        log1.source = Source::Log;
        log1.run = Some(("run-1".into(), Stream::Stderr));
        log1.status = Some(2);
        let mut log2 = hit("run-1", 41, 80, &[(45, "error two")]);
        log2.source = Source::Log;
        log2.run = Some(("run-1".into(), Stream::Stderr));
        log2.status = Some(2);
        let log_rendered = render_text(&self::ranking(vec![log1, log2]), 100_000);
        assert_eq!(
            log_rendered.matches(" · exit 2").count(),
            1,
            "{log_rendered}"
        );
    }

    #[test]
    fn rank_deduplicates_overlapping_class_and_method_and_merges_text_windows() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        // A class whose method overlaps the class span: both match "quasar" and "beacon".
        write(
            "web/beacon.ts",
            "\
export class QuasarBeacon {
  private readonly active = true;

  emitQuasarBeacon(level: number): void {
    if (this.active) {
      console.log('quasar beacon', level);
    }
  }
}
",
        );
        // Distinct files that should not be crowded out by the overlapping class/method pair.
        write(
            "src/alpha.rs",
            "/// Quasar beacon sender.\npub fn send_quasar_beacon() {}\n",
        );
        write(
            "src/beta.rs",
            "/// Quasar beacon receiver.\npub fn recv_quasar_beacon() {}\n",
        );
        // Adjacent 60-line text windows in the same section.
        let mut long_cfg = String::from("[quasar]\n");
        for line in 2..=90 {
            if line == 5 {
                long_cfg.push_str("beacon_alpha = true\n");
            } else if line == 65 {
                long_cfg.push_str("beacon_beta = true\n");
            } else {
                long_cfg.push_str(&format!("entry_{line} = {line}\n"));
            }
        }
        write("config/quasar.ini", &long_cfg);

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let ranked = rank(
            &workspace,
            "quasar beacon",
            &Options {
                limit: 4,
                logs: false,
            },
        )
        .unwrap();
        let files = ranked
            .hits
            .iter()
            .map(|h| h.location.file.as_str())
            .collect::<Vec<_>>();
        // web/beacon.ts takes only 1 slot (not 2 for class + overlapping method),
        // and config/quasar.ini merges its adjacent 1-60 & 61-90 windows into 1-90!
        assert_eq!(
            files.iter().filter(|&&f| f == "web/beacon.ts").count(),
            1,
            "{files:?}"
        );
        assert_eq!(
            files.iter().filter(|&&f| f == "config/quasar.ini").count(),
            1,
            "{files:?}"
        );
        assert!(files.contains(&"src/alpha.rs"), "{files:?}");
        assert!(files.contains(&"src/beta.rs"), "{files:?}");
        let cfg_hit = ranked
            .hits
            .iter()
            .find(|h| h.location.file == "config/quasar.ini")
            .unwrap();
        assert_eq!((cfg_hit.location.start, cfg_hit.location.end), (1, 90));
    }

    #[test]
    fn lookup_boosts_http_route_endpoints_and_traces_cross_layer_graph() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "frontend/orders.ts",
            "\
export async function fetchOrders() {
  return fetch('/api/orders');
}

export async function submitOrder(payload: unknown) {
  return fetch('/api/orders', { method: 'POST', body: JSON.stringify(payload) });
}

export async function loadOrder(id: string) {
  return fetch(`/api/orders/${id}`);
}
",
        );
        write(
            "backend/orders.py",
            "\
from fastapi import APIRouter
from backend.repo import query_orders, save_order, find_order

router = APIRouter()

@router.get('/api/orders')
def list_orders():
    return query_orders()

@router.post('/api/orders')
def create_order():
    return save_order()

@router.get('/api/orders/{order_id}')
def get_order(order_id: str):
    return find_order(order_id)
",
        );
        write(
            "backend/repo.py",
            "\
def query_orders():
    return database.execute('SELECT id FROM purchase_orders')

def save_order():
    return database.execute('INSERT INTO purchase_orders (id) VALUES (1)')

def find_order(order_id):
    return database.execute('SELECT id FROM purchase_orders WHERE id = ?', [order_id])
",
        );
        write(
            "db/schema.sql",
            "CREATE TABLE purchase_orders (\n  id INTEGER PRIMARY KEY\n);\n",
        );
        write(
            "app/api/invoices/[id]/route.ts",
            "\
export async function GET() {
  return Response.json({ ok: true });
}

export async function DELETE() {
  return Response.json({ deleted: true });
}
",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // Method + exact path distinguishes POST from GET on the same route.
        let (post_rank, post_index, post_handlers) =
            rank_with_routes(&workspace, "POST /api/orders", &opts).unwrap();
        assert_eq!(post_rank.hits[0].name, "create_order");
        assert_eq!(post_rank.hits[0].location.file, "backend/orders.py");

        let get_rank = rank(&workspace, "GET /api/orders", &opts).unwrap();
        assert_eq!(get_rank.hits[0].name, "list_orders");

        // Parameterized route template and concrete ID segment both resolve to `get_order`.
        let param_rank = rank(&workspace, "/api/orders/:id", &opts).unwrap();
        assert_eq!(param_rank.hits[0].name, "get_order");

        let concrete_rank = rank(&workspace, "/api/orders/123", &opts).unwrap();
        assert_eq!(concrete_rank.hits[0].name, "get_order");
        assert!(!concrete_rank.unmatched.contains(&"123".to_owned()));

        // Next.js App Router file-path routes resolve even when the URL isn't in the body.
        let nextjs_rank = rank(&workspace, "DELETE /api/invoices/42", &opts).unwrap();
        assert_eq!(
            nextjs_rank.hits[0].location.file,
            "app/api/invoices/[id]/route.ts"
        );
        assert_eq!(nextjs_rank.hits[0].name, "DELETE");

        // With `--graph`, endpoint queries surface frontend callers + downstream SQL table.
        let post_paths = trace_for_lookup(
            post_index.as_ref().unwrap(),
            "POST /api/orders",
            &post_rank.hits,
            &post_handlers,
            true,
        );
        assert!(
            !post_paths.is_empty(),
            "expected cross-layer paths for POST /api/orders"
        );
        let rendered_post = graph::render_section(&post_paths, true, 4096);
        assert!(rendered_post.contains("submitOrder"), "{rendered_post}");
        assert!(rendered_post.contains("create_order"), "{rendered_post}");
        assert!(rendered_post.contains("purchase_orders"), "{rendered_post}");

        let (kw_rank, kw_index, kw_handlers) =
            rank_with_routes(&workspace, "orders endpoint", &opts).unwrap();
        assert_eq!(kw_rank.hits[0].location.file, "backend/orders.py");
        let kw_paths = trace_for_lookup(
            kw_index.as_ref().unwrap(),
            "orders endpoint",
            &kw_rank.hits,
            &kw_handlers,
            true,
        );
        let rendered_kw = graph::render_section(&kw_paths, true, 4096);
        assert!(rendered_kw.contains("HTTP route"), "{rendered_kw}");
        assert!(rendered_kw.contains("purchase_orders"), "{rendered_kw}");
    }

    #[test]
    fn lookup_matches_camel_case_and_snake_case_identifiers_both_ways() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "services/order_service.ts",
            "\
export class OrderService {
  createOrder(id: string): string {
    return id;
  }
}
",
        );
        write(
            "src/billing_client.rs",
            "/// Sends invoices.\npub fn billing_client() -> usize {\n    1\n}\n",
        );
        write(
            "docs/notes.md",
            "# Notes\nEach order is routed to a service after billing reaches the client.\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 5,
            logs: false,
        };

        let snake_to_camel = rank(&workspace, "order_service", &opts).unwrap();
        assert_eq!(snake_to_camel.hits[0].name, "OrderService");

        let camel_to_snake = rank(&workspace, "BillingClient", &opts).unwrap();
        assert_eq!(camel_to_snake.hits[0].name, "billing_client");

        let method_match = rank(&workspace, "create_order", &opts).unwrap();
        assert_eq!(method_match.hits[0].name, "OrderService::createOrder");

        // Ordinary identifier lookups never build the code graph index.
        assert!(!workspace.state.join("index.json").exists());
    }

    #[test]
    fn doc_crowding_is_capped_for_code_queries_but_not_explicit_doc_queries() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"billingapp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("src/lib.rs", "pub mod gateway;\npub mod idempotency;\n");
        // Three verbose Markdown docs repeating the user's exact English phrasing.
        write(
            "docs/benchmarks.md",
            concat!(
                "### Billing gateway idempotency replay and duplicate charge benchmarks\n",
                "Billing gateway idempotency replay avoids duplicate invoice charges.\n",
                "Measuring billing gateway idempotency replay and duplicate charge overhead.\n",
            ),
        );
        write(
            "docs/reference.md",
            concat!(
                "### Billing gateway idempotency replay to avoid duplicate charges\n",
                "The billing gateway idempotency replay layer avoids duplicate invoice charges.\n",
            ),
        );
        write(
            "docs/comparison.md",
            concat!(
                "### Billing gateway idempotency replay vs duplicate invoice charges\n",
                "Idempotency replay in the billing gateway avoids duplicate charges cleanly.\n",
            ),
        );
        // Concise implementation code that actually implements the feature.
        write(
            "src/gateway.rs",
            concat!(
                "use crate::idempotency::IdempotencyStore;\n",
                "/// Billing gateway state preventing duplicate invoice charges via idempotency replay.\n",
                "pub struct BillingGateway {\n",
                "    pub store: IdempotencyStore,\n",
                "}\n",
            ),
        );
        write(
            "src/idempotency.rs",
            concat!(
                "/// Idempotency replay store preventing duplicate invoice charges.\n",
                "pub struct IdempotencyStore;\n",
                "/// Replays prior billing responses to avoid duplicate invoice charges.\n",
                "pub fn replay_idempotent_charge(_store: &IdempotencyStore) {}\n",
            ),
        );
        // A doc-only topic with no real code implementation.
        write(
            "docs/onboarding.md",
            "# Onboarding checklist\nComplete badge provisioning and payroll enrollment.\n",
        );
        write(
            "docs/handbook.md",
            "# Team handbook\nBadge provisioning and payroll enrollment steps.\n",
        );
        write(
            "docs/policies.md",
            "# Office policies\nPayroll enrollment and badge provisioning FAQ.\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };

        // 1. Implementation query with --limit 3: at most 1 doc in top 3, and code hits surface!
        let impl_q = "how does billing gateway idempotency replay avoid duplicate invoice charges";
        let top3 = rank(
            &workspace,
            impl_q,
            &Options {
                limit: 3,
                logs: false,
            },
        )
        .unwrap();
        assert_eq!(top3.hits.len(), 3);
        let docs_in_top3 = top3.hits.iter().filter(|h| h.source == Source::Doc).count();
        let code_in_top3 = top3
            .hits
            .iter()
            .filter(|h| h.source == Source::Code)
            .count();
        assert!(
            docs_in_top3 <= 1,
            "docs should not crowd out top 3: {:?}",
            top3.hits
                .iter()
                .map(|h| (&h.source, &h.location.file, h.score))
                .collect::<Vec<_>>()
        );
        assert!(code_in_top3 >= 2, "expected >= 2 code hits in top 3");

        // 2. Explicit doc query keeps docs ranked on top without doc capping.
        let doc_q = "benchmarks billing gateway idempotency replay duplicate charges";
        let doc_rank = rank(
            &workspace,
            doc_q,
            &Options {
                limit: 3,
                logs: false,
            },
        )
        .unwrap();
        assert_eq!(doc_rank.hits[0].source, Source::Doc);
        assert_eq!(doc_rank.hits[0].location.file, "docs/benchmarks.md");

        // 3. Doc-only query keeps all 3 matching docs in top 3.
        let doc_only = rank(
            &workspace,
            "badge provisioning payroll enrollment",
            &Options {
                limit: 3,
                logs: false,
            },
        )
        .unwrap();
        assert_eq!(
            doc_only
                .hits
                .iter()
                .filter(|h| h.source == Source::Doc)
                .count(),
            3
        );

        // 4. Graph seed augmentation feeds top code symbols cleanly into `trace_for_lookup`
        //    even under `--limit 1`.
        let RankedLookup {
            ranking: limited,
            index: cached_index,
            overlay: _,
            route_handlers,
            graph_seeds,
        } = rank_with_routes_and_seeds(
            &workspace,
            impl_q,
            &Options {
                limit: 1,
                logs: false,
            },
            true,
        )
        .unwrap();
        assert!(graph_seeds.len() >= 2, "expected code graph seeds");
        let merged = merge_graph_seeds(&limited.hits, &graph_seeds);
        let index = match cached_index {
            Some(i) => i,
            None => Index::open(&workspace).unwrap(),
        };
        let paths = trace_for_lookup(&index, impl_q, &merged, &route_handlers, true);
        assert!(
            !paths.is_empty(),
            "expected graph paths between BillingGateway and IdempotencyStore/replay_idempotent_charge"
        );
    }

    #[test]
    fn idl_schemas_rank_as_code_and_trace_cross_language_in_lookup_graph() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"idl_lookup\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "proto/common.proto",
            "syntax = \"proto3\";\n// Monetary amount in nanos.\nmessage Money {\n  int64 nanos = 1;\n}\n",
        );
        write(
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"proto/common.proto\";\n",
                "message CreateOrderRequest {\n",
                "  Money total = 1;\n",
                "}\n",
                "message ProtoOrder {\n",
                "  string id = 1;\n",
                "  Money total = 2;\n",
                "}\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                "}\n",
            ),
        );
        write(
            "src/lib.rs",
            concat!(
                "pub fn submit_proto_order(req: pb::CreateOrderRequest) -> pb::ProtoOrder {\n",
                "    pb::OrderServiceClient::CreateOrder(req)\n",
                "}\n",
            ),
        );
        write(
            "schema/billing.graphql",
            concat!(
                "type Currency {\n",
                "  code: String!\n",
                "}\n",
                "type BillingInvoice {\n",
                "  id: ID!\n",
                "  currency: Currency!\n",
                "}\n",
                "type Query {\n",
                "  billingInvoice(id: ID!): BillingInvoice\n",
                "}\n",
            ),
        );
        write(
            "prisma/schema.prisma",
            concat!(
                "model AccountHolder {\n",
                "  id Int @id\n",
                "}\n",
                "model PurchaseLedger {\n",
                "  id       Int           @id\n",
                "  holderId Int\n",
                "  holder   AccountHolder @relation(fields: [holderId], references: [id])\n",
                "}\n",
            ),
        );
        write(
            "web/clients.ts",
            concat!(
                "import { PrismaClient } from '@prisma/client';\n",
                "export function submitTsOrder(client: OrderServiceClient, req: CreateOrderRequest) {\n",
                "  return client.createOrder(req);\n",
                "}\n",
                "export function resolveBillingInvoice(resolver: QueryResolver, id: string) {\n",
                "  return resolver.billingInvoice(id);\n",
                "}\n",
                "export function loadPurchaseLedger(prisma: PrismaClient, id: number) {\n",
                "  return prisma.purchaseLedger.findUnique({ where: { id } });\n",
                "}\n",
            ),
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };

        // 1. All three IDL formats rank as `Source::Code` with indexed symbol kinds (not `text`).
        for (query, expected_file, expected_kind, expected_name) in [
            (
                "OrderService CreateOrder",
                "proto/orders.proto",
                "rpc",
                "OrderService::CreateOrder",
            ),
            (
                "billingInvoice BillingInvoice",
                "schema/billing.graphql",
                "query",
                "Query::billingInvoice",
            ),
            (
                "PurchaseLedger AccountHolder",
                "prisma/schema.prisma",
                "model",
                "PurchaseLedger",
            ),
        ] {
            let ranking = rank(
                &workspace,
                query,
                &Options {
                    limit: 8,
                    logs: false,
                },
            )
            .unwrap();
            let hit = ranking
                .hits
                .iter()
                .find(|h| h.location.file == expected_file && h.name == expected_name)
                .unwrap_or_else(|| {
                    panic!(
                        "query {query:?} missing ({expected_file}, {expected_name}) in {:?}",
                        ranking
                            .hits
                            .iter()
                            .map(|h| (&h.source, &h.location.file, &h.kind, &h.name))
                            .collect::<Vec<_>>()
                    )
                });
            assert_eq!(hit.source, Source::Code, "{query}");
            assert_eq!(hit.kind, expected_kind, "{query}");
        }

        // 2. `lookup --graph` traces Rust client -> .proto rpc -> .proto message cleanly.
        let index = Index::open(&workspace).unwrap();
        let trace_query = |q: &str| {
            let ranked = rank_with_routes_and_seeds(
                &workspace,
                q,
                &Options {
                    limit: 8,
                    logs: false,
                },
                true,
            )
            .unwrap();
            let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
            trace_for_lookup(&index, q, &merged, &ranked.route_handlers, true)
        };

        let rust_proto = trace_query("how does submit_proto_order connect to Money?");
        assert!(!rust_proto.is_empty(), "expected Rust -> Protobuf path");
        assert!(rust_proto[0].directed, "{rust_proto:?}");
        assert!(rust_proto[0].cross_language, "{rust_proto:?}");
        assert!(
            rust_proto[0]
                .steps
                .iter()
                .all(|s| s.from.kind != "file" && s.to.kind != "file"),
            "IDL trace must not route through generic [file] nodes: {rust_proto:?}"
        );
        assert_eq!(rust_proto[0].end.name, "Money");
        assert_eq!(rust_proto[0].end.language, Some("Protobuf"));

        if justless_syntax::polyglot::Grammar::TypeScript.is_available() {
            // TS client -> .proto rpc -> .proto message
            let ts_proto = trace_query("how does submitTsOrder connect to ProtoOrder?");
            assert!(
                !ts_proto.is_empty(),
                "expected TS -> Protobuf rpc -> message"
            );
            assert!(ts_proto[0].directed, "{ts_proto:?}");
            assert!(ts_proto[0].cross_language, "{ts_proto:?}");
            assert_eq!(ts_proto[0].start.name, "submitTsOrder");
            assert_eq!(ts_proto[0].steps[0].to.name, "OrderService::CreateOrder");
            assert_eq!(ts_proto[0].steps[0].to.kind, "rpc");
            assert_eq!(ts_proto[0].end.name, "ProtoOrder");
            assert_eq!(ts_proto[0].end.kind, "message");

            // TS resolver -> .graphql Query -> type
            let ts_gql = trace_query("how does resolveBillingInvoice connect to Currency?");
            assert!(!ts_gql.is_empty(), "expected TS -> GraphQL Query -> type");
            assert!(ts_gql[0].directed, "{ts_gql:?}");
            assert!(ts_gql[0].cross_language, "{ts_gql:?}");
            assert_eq!(ts_gql[0].start.name, "resolveBillingInvoice");
            assert_eq!(ts_gql[0].steps[0].to.name, "Query::billingInvoice");
            assert_eq!(ts_gql[0].steps[0].to.kind, "query");
            assert_eq!(ts_gql[0].steps[1].to.name, "BillingInvoice");
            assert_eq!(ts_gql[0].end.name, "Currency");
            assert_eq!(ts_gql[0].end.language, Some("GraphQL"));

            // TS repo -> .prisma model -> related model
            let ts_prisma = trace_query("how does loadPurchaseLedger connect to AccountHolder?");
            assert!(!ts_prisma.is_empty(), "expected TS -> Prisma model path");
            assert!(ts_prisma[0].directed, "{ts_prisma:?}");
            assert!(ts_prisma[0].cross_language, "{ts_prisma:?}");
            assert_eq!(ts_prisma[0].start.name, "loadPurchaseLedger");
            assert_eq!(ts_prisma[0].steps[0].to.name, "PurchaseLedger");
            assert_eq!(ts_prisma[0].steps[0].to.kind, "model");
            assert_eq!(ts_prisma[0].end.name, "AccountHolder");
            assert_eq!(ts_prisma[0].end.language, Some("Prisma"));
        }
    }

    #[test]
    fn lookup_and_graph_trace_openapi_endpoints_schemas_and_cross_layer_routes() {
        if !justless_syntax::polyglot::Grammar::Python.is_available()
            || !justless_syntax::polyglot::Grammar::TypeScript.is_available()
        {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "api/common.yaml",
            "openapi: 3.0.3\ncomponents:\n  schemas:\n    Money:\n      type: object\n",
        );
        write(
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
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
            ),
        );
        write(
            "backend/orders.py",
            concat!(
                "from fastapi import APIRouter\n",
                "router = APIRouter(prefix=\"/api/v1\")\n\n",
                "@router.get(\"/orders/{order_id}\")\n",
                "def get_order_handler(order_id: str):\n",
                "    return {\"id\": order_id}\n",
            ),
        );
        write(
            "web/orders.ts",
            concat!(
                "export async function fetchOrder(id: string) {\n",
                "  return fetch(`/api/v1/orders/${id}`);\n",
                "}\n",
            ),
        );
        write(
            "package.json",
            "{\"name\": \"demo\", \"dependencies\": {\"openapi\": \"3.0.0\"}}\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };

        // 1. Route query boosts OpenAPI endpoint AND backend handler as Source::Code.
        let (ranking, index, route_handlers) = rank_with_routes(
            &workspace,
            "GET /api/v1/orders/42",
            &Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let index = index.unwrap();
        assert!(
            ranking.hits.iter().any(|h| h.source == Source::Code
                && h.location.file == "api/openapi.yaml"
                && h.kind == "endpoint"
                && h.name == "getOrder"),
            "OpenAPI endpoint missing from route lookup: {:?}",
            ranking
                .hits
                .iter()
                .map(|h| (&h.source, &h.location.file, &h.kind, &h.name))
                .collect::<Vec<_>>()
        );
        assert!(
            ranking
                .hits
                .iter()
                .any(|h| h.location.file == "backend/orders.py" && h.name == "get_order_handler"),
            "Python handler missing from route lookup"
        );
        assert!(
            !route_handlers.is_empty(),
            "route_handlers should include matched endpoint/handler"
        );

        // 2. `lookup --graph` traces frontend fetchOrder -> OpenAPI getOrder -> Order -> Money.
        let trace_query = |q: &str| {
            let ranked = rank_with_routes_and_seeds(
                &workspace,
                q,
                &Options {
                    limit: 8,
                    logs: false,
                },
                true,
            )
            .unwrap();
            let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
            trace_for_lookup(&index, q, &merged, &ranked.route_handlers, true)
        };
        let paths = trace_query("how does fetchOrder connect to Money?");
        assert!(!paths.is_empty(), "expected TS -> OpenAPI -> Money path");
        assert!(paths[0].directed, "{paths:?}");
        assert_eq!(paths[0].start.name, "fetchOrder");
        assert_eq!(paths[0].steps[0].to.name, "getOrder");
        assert_eq!(paths[0].steps[0].to.kind, "endpoint");
        assert_eq!(paths[0].end.name, "Money");
        assert_eq!(paths[0].end.kind, "schema");

        // Route-intent `--graph` query also traces cross-layer route paths.
        let route_paths = trace_query("GET /api/v1/orders/42");
        assert!(
            !route_paths.is_empty(),
            "route query --graph should connect frontend/OpenAPI/backend"
        );
    }

    #[test]
    fn lookup_graph_traces_openapi_backend_frontend_sql_and_route_verb_intent() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "api/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "paths:\n",
                "  /api/orders:\n",
                "    get:\n",
                "      operationId: listOrders\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "    post:\n",
                "      operationId: createOrder\n",
                "      responses:\n",
                "        '201':\n",
                "          description: created\n",
            ),
        );
        write(
            "backend/orders.py",
            concat!(
                "from fastapi import APIRouter\n",
                "from backend.repo import query_orders, save_order\n",
                "router = APIRouter()\n\n",
                "@router.get('/api/orders')\n",
                "def list_orders():\n",
                "    return query_orders()\n\n",
                "@router.post('/api/orders')\n",
                "def create_order():\n",
                "    return save_order()\n",
            ),
        );
        write(
            "backend/repo.py",
            concat!(
                "def query_orders():\n",
                "    return db.execute('SELECT id FROM active_orders')\n\n",
                "def save_order():\n",
                "    return db.execute('INSERT INTO purchase_orders (id) VALUES (1)')\n",
            ),
        );
        write(
            "frontend/orders.ts",
            concat!(
                "export async function fetchOrders() {\n",
                "  return fetch('/api/orders');\n",
                "}\n\n",
                "export async function submitOrder(payload: unknown) {\n",
                "  return fetch('/api/orders', { method: 'POST', body: JSON.stringify(payload) });\n",
                "}\n",
            ),
        );
        write(
            "db/schema.sql",
            concat!(
                "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
                "CREATE VIEW active_orders AS SELECT id FROM purchase_orders;\n",
            ),
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // 1. `GET /api/orders` surfaces OpenAPI `listOrders`, backend `list_orders`,
        //    and frontend caller `fetchOrders` ahead of mismatched `POST` hits.
        let get_rank = rank(&workspace, "GET /api/orders", &opts).unwrap();
        let top4: Vec<&str> = get_rank
            .hits
            .iter()
            .take(4)
            .map(|h| h.name.as_str())
            .collect();
        assert!(top4.contains(&"listOrders"), "missing OpenAPI op: {top4:?}");
        assert!(
            top4.contains(&"list_orders"),
            "missing Python handler: {top4:?}"
        );
        assert!(
            top4.contains(&"fetchOrders"),
            "missing frontend caller in top 4: {top4:?}"
        );

        // 2. `create order endpoint` with `--graph` infers POST intent, surfaces
        //    OpenAPI `createOrder` + backend `create_order` + frontend `submitOrder`,
        //    and traces cross-layer structural paths to both OpenAPI and SQL!
        let ranked =
            rank_with_routes_and_seeds(&workspace, "create order endpoint", &opts, true).unwrap();
        let names: Vec<&str> = ranked
            .ranking
            .hits
            .iter()
            .take(4)
            .map(|h| h.name.as_str())
            .collect();
        assert!(
            names.contains(&"createOrder"),
            "missing OpenAPI createOrder: {names:?}"
        );
        assert!(
            names.contains(&"create_order"),
            "missing backend create_order: {names:?}"
        );
        assert!(
            names.contains(&"submitOrder"),
            "missing frontend submitOrder: {names:?}"
        );

        let index = ranked.index.as_ref().unwrap();
        let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
        let paths = trace_for_lookup(
            index,
            "create order endpoint",
            &merged,
            &ranked.route_handlers,
            true,
        );
        let rendered = graph::render_section(&paths, true, 8192);
        assert!(
            rendered.contains("submitOrder")
                && rendered.contains("create_order")
                && rendered.contains("purchase_orders"),
            "expected full frontend -> backend -> SQL chain:\n{rendered}"
        );
        assert!(
            rendered.contains("createOrder") && rendered.contains("OpenAPI"),
            "expected OpenAPI operation with OpenAPI language tag in graph paths:\n{rendered}"
        );
    }

    #[test]
    fn lookup_graph_traces_rust_trait_dispatch_without_mega_hub_detours() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"traitlook\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "pub mod workspace;\npub mod scanner;\npub mod worker;\npub mod runner;\npub mod callers;\n",
        );
        write("src/workspace.rs", "pub struct Workspace;\n");
        write(
            "src/scanner.rs",
            "/// Scanner trait for dynamic dispatch.\npub trait Scanner {\n    fn scan(&self) -> u32;\n}\n",
        );
        // Put extra methods on `Worker` so the 2-per-file BM25 cap alone would drop `Worker::scan`.
        write(
            "src/worker.rs",
            concat!(
                "use crate::scanner::Scanner;\n",
                "use crate::workspace::Workspace;\n",
                "pub struct Worker { pub ws: Workspace }\n",
                "impl Worker {\n",
                "    pub fn new(ws: Workspace) -> Self { Self { ws } }\n",
                "    pub fn label(&self) -> &'static str { \"worker\" }\n",
                "}\n",
                "impl Scanner for Worker {\n",
                "    fn scan(&self) -> u32 { 42 }\n",
                "}\n",
            ),
        );
        write(
            "src/runner.rs",
            concat!(
                "use crate::scanner::Scanner;\n",
                "use crate::workspace::Workspace;\n",
                "pub fn run_dyn(s: &dyn Scanner, _ws: &Workspace) -> u32 {\n",
                "    s.scan()\n",
                "}\n",
            ),
        );
        let mut callers = String::from("use crate::workspace::Workspace;\n");
        for i in 0..70 {
            callers.push_str(&format!("pub fn hub_user_{i}(_ws: &Workspace) {{}}\n"));
        }
        write("src/callers.rs", &callers);

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let index = Index::open(&workspace).unwrap();
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // 1. `lookup --graph "Scanner trait dispatch"` connects `run_dyn -> Scanner::scan -> Worker::scan`
        //    with `dispatch` label and ZERO mega-hub `Workspace` detours!
        let ranked =
            rank_with_routes_and_seeds(&workspace, "Scanner trait dispatch", &opts, true).unwrap();
        let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
        let paths = trace_for_lookup(
            &index,
            "Scanner trait dispatch",
            &merged,
            &ranked.route_handlers,
            true,
        );
        let rendered = graph::render_section(&paths, true, 8192);
        assert!(
            paths.iter().any(|p| p.directed
                && p.start.name.ends_with("run_dyn")
                && p.steps.iter().any(|s| s.kind == "dispatch"
                    && s.from.name.ends_with("Scanner::scan")
                    && s.to.name.ends_with("Worker::scan"))),
            "expected directed run_dyn -> Scanner::scan -> Worker::scan dispatch chain:\n{rendered}\n{paths:?}"
        );
        assert!(
            !rendered.contains("Workspace"),
            "mega-hub Workspace must not appear in trait dispatch paths:\n{rendered}"
        );

        // 2. Relational query `"how does run_dyn connect to Worker?"` also finds the dispatch chain!
        let rel_q = "how does run_dyn connect to Worker?";
        let rel_ranked = rank_with_routes_and_seeds(&workspace, rel_q, &opts, true).unwrap();
        let rel_merged = merge_graph_seeds(&rel_ranked.ranking.hits, &rel_ranked.graph_seeds);
        let rel_paths = graph::trace_in(&index, rel_q, &rel_merged);
        assert!(
            rel_paths.iter().any(|p| p.directed
                && p.start.name.ends_with("run_dyn")
                && p.steps.iter().any(|s| s.kind == "dispatch"
                    && s.from.name.ends_with("Scanner::scan")
                    && s.to.name.ends_with("Worker::scan"))),
            "relational query missed trait-dispatch chain: {rel_paths:?}"
        );
    }

    #[test]
    fn lookup_warm_and_cold_parity_after_single_file_edit_and_bulk_delete() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        // Seed 40 files so a single-file edit stays in the incremental delta segment.
        for i in 0..40 {
            write(
                &format!("src/mod_{i:02}.rs"),
                &format!(
                    "/// Handles shard {i} retries.\npub fn process_shard_{i}(n: u32) -> u32 {{ n + {i} }}\n"
                ),
            );
        }
        write(
            "src/target.rs",
            "/// Initial retry backoff.\npub fn retry_backoff(attempt: u32) -> u32 { attempt * 10 }\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };
        let list_store = || -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(workspace.state.join("lookup"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // Cold build creates `base-1.seg` only.
        let initial = rank(&workspace, "retry backoff", &opts).unwrap();
        assert_eq!(initial.hits[0].name, "retry_backoff");
        let files_before = list_store();
        assert!(
            files_before.contains(&"base-1.seg".to_owned()),
            "{files_before:?}"
        );
        assert!(
            !files_before.iter().any(|n| n.starts_with("delta-")),
            "{files_before:?}"
        );

        // Single-file edit: warm refresh keeps `base-1.seg` untouched and writes a small `delta-*.seg`.
        write(
            "src/target.rs",
            "/// Exponential jittered retry backoff.\npub fn retry_backoff_jitter(attempt: u32) -> u32 { attempt * 20 }\n",
        );
        let warm_rank = rank(&workspace, "jittered retry backoff", &opts).unwrap();
        let warm_text = render_text(&warm_rank, 4096);
        let warm_json = render_json("jittered retry backoff", &warm_rank, 4096).unwrap();
        let files_after_edit = list_store();
        assert!(
            files_after_edit.contains(&"base-1.seg".to_owned()),
            "single-file edit must keep base-1.seg intact: {files_after_edit:?}"
        );
        assert!(
            files_after_edit.iter().any(|n| n.starts_with("delta-")),
            "single-file edit must populate incremental delta segment: {files_after_edit:?}"
        );

        // Rebuild cold and compare warm vs cold output byte-for-byte!
        fs::remove_dir_all(workspace.state.join("lookup")).unwrap();
        let cold_rank = rank(&workspace, "jittered retry backoff", &opts).unwrap();
        let cold_text = render_text(&cold_rank, 4096);
        let cold_json = render_json("jittered retry backoff", &cold_rank, 4096).unwrap();
        assert_eq!(warm_text, cold_text, "warm/cold text parity mismatch");
        assert_eq!(warm_json, cold_json, "warm/cold JSON parity mismatch");

        // Bulk deletion (> 1/8 of base files) without editing remaining files compacts base cleanly!
        for i in 0..10 {
            fs::remove_file(root.join(format!("src/mod_{i:02}.rs"))).unwrap();
        }
        let warm_del = rank(&workspace, "shard retries", &opts).unwrap();
        let warm_del_json = render_json("shard retries", &warm_del, 4096).unwrap();
        let files_after_del = list_store();
        assert!(
            files_after_del.contains(&"base-2.seg".to_owned()),
            "bulk deletion > 1/8 of base must compact base: {files_after_del:?}"
        );
        assert!(
            !files_after_del.iter().any(|n| n.starts_with("delta-")),
            "{files_after_del:?}"
        );
        fs::remove_dir_all(workspace.state.join("lookup")).unwrap();
        let cold_del = rank(&workspace, "shard retries", &opts).unwrap();
        let cold_del_json = render_json("shard retries", &cold_del, 4096).unwrap();
        assert_eq!(
            warm_del_json, cold_del_json,
            "warm/cold parity mismatch after bulk delete compaction"
        );
    }

    #[test]
    fn lookup_and_graph_support_asyncapi_2x_3x_addresses_consumers_and_warm_cold_parity() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"asyncapi_lookup\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "pub mod workspace;\npub mod consumer;\npub mod callers;\n",
        );
        write("src/workspace.rs", "pub struct Workspace;\n");
        let mut callers = String::from("use crate::workspace::Workspace;\n");
        for i in 0..70 {
            callers.push_str(&format!("pub fn hub_caller_{i}(_ws: &Workspace) {{}}\n"));
        }
        write("src/callers.rs", &callers);

        // Shared AsyncAPI 2.6 schemas.
        write(
            "events/common.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "components:\n",
                "  schemas:\n",
                "    Money:\n",
                "      type: object\n",
                "      properties:\n",
                "        cents:\n",
                "          type: integer\n",
            ),
        );
        // AsyncAPI 2.6 YAML spec with billing channel.
        write(
            "events/billing.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "info:\n",
                "  title: Billing Events\n",
                "  version: 1.0.0\n",
                "channels:\n",
                "  billing/{tenant}/invoices:\n",
                "    publish:\n",
                "      operationId: publishBillingInvoice\n",
                "      message:\n",
                "        $ref: '#/components/messages/InvoiceIssued'\n",
                "components:\n",
                "  messages:\n",
                "    InvoiceIssued:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/InvoicePayload'\n",
                "  schemas:\n",
                "    InvoicePayload:\n",
                "      type: object\n",
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
            ),
        );
        // AsyncAPI 3.0 JSON spec with `address: "orders.created"` alias on channel `orderCreated`.
        write(
            "events/asyncapi.json",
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
    "onOrderCreated": {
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
        "properties": {
          "orderId": { "type": "string" },
          "total": { "$ref": "./common.yaml#/components/schemas/Money" }
        }
      }
    }
  }
}
"##,
        );
        // Rust consumer using the schema struct AND the mega-hub Workspace.
        write(
            "src/consumer.rs",
            concat!(
                "use crate::workspace::Workspace;\n",
                "pub struct OrderCreatedPayload {\n",
                "    pub order_id: String,\n",
                "}\n",
                "pub fn consume_order(payload: OrderCreatedPayload, _ws: &Workspace) -> usize {\n",
                "    payload.order_id.len()\n",
                "}\n",
                "pub fn publish_billing_invoice(_ws: &Workspace) -> &'static str {\n",
                "    \"billing/{tenant}/invoices\"\n",
                "}\n",
            ),
        );
        // Python consumer matching the AsyncAPI 3.0 operation.
        write(
            "worker/consumer.py",
            "def on_order_created(event):\n    return event\n",
        );
        // Ordinary YAML/JSON configs must remain non-IDL (`Source::Text`).
        write(
            "package.json",
            "{\"name\": \"events-demo\", \"dependencies\": {\"asyncapi\": \"3.0.0\"}}\n",
        );
        write(
            "docker-compose.yml",
            "version: '3.8'\nservices:\n  broker:\n    image: asyncapi/cli\n",
        );
        write(
            "config/broker.json5",
            "{\n  // billing channel broker config\n  retries: 5,\n}\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // 1. Natural-language query using AsyncAPI 3.x channel address hits channel & schema as Code.
        let addr_rank = rank(&workspace, "orders.created event schema", &opts).unwrap();
        assert!(
            addr_rank.hits.iter().any(|h| h.source == Source::Code
                && h.location.file == "events/asyncapi.json"
                && h.kind == "channel"
                && h.name == "orderCreated"),
            "missing AsyncAPI 3.0 channel hit via address alias: {:?}",
            addr_rank
                .hits
                .iter()
                .map(|h| (&h.source, &h.location.file, &h.kind, &h.name))
                .collect::<Vec<_>>()
        );
        assert!(
            addr_rank.hits.iter().any(|h| h.source == Source::Code
                && h.location.file == "events/asyncapi.json"
                && h.kind == "schema"
                && h.name == "OrderCreatedPayload"),
            "missing AsyncAPI 3.0 schema hit"
        );

        // 2. Natural-language AsyncAPI channel query hits the exact 2.6 YAML channel chunk first.
        let billing_rank = rank(&workspace, "asyncapi channel billing", &opts).unwrap();
        assert_eq!(billing_rank.hits[0].source, Source::Code);
        assert_eq!(billing_rank.hits[0].location.file, "events/billing.yaml");
        assert_eq!(billing_rank.hits[0].kind, "channel");
        assert_eq!(billing_rank.hits[0].name, "billing/{tenant}/invoices");

        // 3. Ordinary YAML/JSON configs stay `Source::Text`, never `Source::Code`.
        let cfg_rank = rank(&workspace, "docker-compose.yml broker image", &opts).unwrap();
        let compose_hit = cfg_rank
            .hits
            .iter()
            .find(|h| h.location.file == "docker-compose.yml")
            .unwrap();
        assert_eq!(compose_hit.source, Source::Text);
        let pkg_rank = rank(&workspace, "package.json events-demo", &opts).unwrap();
        let pkg_hit = pkg_rank
            .hits
            .iter()
            .find(|h| h.location.file == "package.json")
            .unwrap();
        assert_eq!(pkg_hit.source, Source::Text);

        // Ordinary non-relational lookup must never open/build the code-graph index.
        assert!(!workspace.state.join("index.bin").exists());
        assert!(!workspace.state.join("index.json").exists());

        // 4. `lookup --graph "orders.created consumer"` traces AsyncAPI -> consumer
        //    with `"AsyncAPI"` language tag, `cross_language: true`, and zero Workspace detours!
        let index = Index::open(&workspace).unwrap();
        let ranked =
            rank_with_routes_and_seeds(&workspace, "orders.created consumer", &opts, true).unwrap();
        let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
        let paths = trace_for_lookup(
            &index,
            "orders.created consumer",
            &merged,
            &ranked.route_handlers,
            true,
        );
        let rendered = graph::render_section(&paths, true, 8192);
        assert!(
            !paths.is_empty(),
            "expected cross-language AsyncAPI graph paths"
        );
        assert!(
            paths.iter().any(|p| p.cross_language
                && (p.start.language == Some("AsyncAPI")
                    || p.end.language == Some("AsyncAPI")
                    || p.steps.iter().any(|s| s.from.language == Some("AsyncAPI")
                        || s.to.language == Some("AsyncAPI")))),
            "expected cross-language AsyncAPI path:\n{rendered}\n{paths:?}"
        );
        assert!(
            rendered.contains("AsyncAPI"),
            "expected AsyncAPI language tag:\n{rendered}"
        );
        assert!(
            rendered.contains("orderCreated")
                && (rendered.contains("OrderCreated") || rendered.contains("onOrderCreated"))
                && (rendered.contains("consume_order") || rendered.contains("on_order_created")),
            "expected AsyncAPI channel -> message/op -> code consumer in graph paths:\n{rendered}"
        );
        assert!(
            !rendered.contains("Workspace"),
            "mega-hub Workspace must not appear as intermediate bridge:\n{rendered}"
        );

        // 4b. AsyncAPI 2.6 YAML `--graph` traces Rust producer -> operation -> channel cleanly.
        let yaml_ranked =
            rank_with_routes_and_seeds(&workspace, "asyncapi channel billing", &opts, true)
                .unwrap();
        let yaml_merged = merge_graph_seeds(&yaml_ranked.ranking.hits, &yaml_ranked.graph_seeds);
        let yaml_paths = trace_for_lookup(
            &index,
            "asyncapi channel billing",
            &yaml_merged,
            &yaml_ranked.route_handlers,
            true,
        );
        let yaml_rendered = graph::render_section(&yaml_paths, true, 8192);
        assert!(
            yaml_paths.iter().any(|p| p.directed
                && p.cross_language
                && p.start.name.ends_with("publish_billing_invoice")
                && p.end.language == Some("AsyncAPI")),
            "expected directed Rust -> AsyncAPI 2.6 YAML path:\n{yaml_rendered}\n{yaml_paths:?}"
        );
        assert!(
            !yaml_rendered.contains("Workspace"),
            "mega-hub Workspace leaked into AsyncAPI 2.6 YAML path:\n{yaml_rendered}"
        );

        // 5. Relational query using AsyncAPI 3.x channel address connects channel -> message -> schema -> Rust consumer.
        let rel_q = "how does orders.created connect to consume_order?";
        let rel_ranked = rank_with_routes_and_seeds(&workspace, rel_q, &opts, true).unwrap();
        let rel_merged = merge_graph_seeds(&rel_ranked.ranking.hits, &rel_ranked.graph_seeds);
        let rel_paths = graph::trace_in(&index, rel_q, &rel_merged);
        let rel_rendered = graph::render_section(&rel_paths, true, 8192);
        assert!(
            !rel_paths.is_empty(),
            "expected relational path from orders.created address to consume_order"
        );
        assert!(rel_paths[0].cross_language, "{rel_paths:?}");
        assert!(
            rel_rendered.contains("orderCreated")
                && rel_rendered.contains("OrderCreated")
                && rel_rendered.contains("consume_order")
                && rel_rendered.contains("AsyncAPI"),
            "expected orders.created -> OrderCreated -> consume_order chain:\n{rel_rendered}"
        );
        assert!(
            !rel_rendered.contains("Workspace"),
            "mega-hub Workspace leaked into AsyncAPI relational path:\n{rel_rendered}"
        );

        // 6. Warm/cold lookup store parity after an incremental AsyncAPI spec edit.
        write(
            "events/billing.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "info:\n",
                "  title: Billing Settlement Events\n",
                "  version: 2.0.0\n",
                "channels:\n",
                "  billing/{tenant}/settlements:\n",
                "    publish:\n",
                "      operationId: publishBillingSettlement\n",
                "      message:\n",
                "        $ref: '#/components/messages/InvoiceIssued'\n",
                "components:\n",
                "  messages:\n",
                "    InvoiceIssued:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/InvoicePayload'\n",
                "  schemas:\n",
                "    InvoicePayload:\n",
                "      type: object\n",
            ),
        );
        let warm_rank = rank(&workspace, "asyncapi channel billing settlements", &opts).unwrap();
        let warm_text = render_text(&warm_rank, 4096);
        let warm_json =
            render_json("asyncapi channel billing settlements", &warm_rank, 4096).unwrap();
        assert_eq!(warm_rank.hits[0].name, "billing/{tenant}/settlements");

        fs::remove_dir_all(workspace.state.join("lookup")).unwrap();
        let cold_rank = rank(&workspace, "asyncapi channel billing settlements", &opts).unwrap();
        let cold_text = render_text(&cold_rank, 4096);
        let cold_json =
            render_json("asyncapi channel billing settlements", &cold_rank, 4096).unwrap();
        assert_eq!(warm_text, cold_text, "AsyncAPI warm/cold text mismatch");
        assert_eq!(warm_json, cold_json, "AsyncAPI warm/cold JSON mismatch");
    }

    #[test]
    fn lookup_and_graph_support_zig_elixir_cpp_and_build_files() {
        // Verify polyglot & build-file paths are never misparsed as HTTP route queries.
        for path in [
            "/src/orders.zig",
            "/lib/my_app/orders.ex",
            "/test/my_app/orders_test.exs",
            "/src/orders.c",
            "/include/orders.h",
            "/include/order_service.hpp",
            "/include/order_service.hh",
            "/include/order_service.hxx",
            "/src/order_service.cc",
            "/src/order_service.cpp",
            "/src/order_service.cxx",
            "/defs/rules.bzl",
            "/cmake/OrderHelpers.cmake",
            "/docs/guide.mdx",
            "/config/settings.json5",
        ] {
            assert!(
                parse_route_query(path).is_none(),
                "source/build path {path} must not trigger HTTP route parsing"
            );
        }

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };

        // Zig cross-file module + caller
        write(
            "src/orders.zig",
            "pub fn create_zig_order(amount: u32) u32 {\n    return amount + 1;\n}\n",
        );
        write(
            "src/main.zig",
            concat!(
                "const orders = @import(\"./orders.zig\");\n",
                "pub fn run_zig_order() u32 {\n",
                "    return orders.create_zig_order(42);\n",
                "}\n",
            ),
        );
        // Elixir cross-file modules + caller
        write(
            "lib/my_app/orders.ex",
            concat!(
                "defmodule MyApp.Orders do\n",
                "  def create_elixir_order(attrs) do\n",
                "    attrs\n",
                "  end\n",
                "end\n",
            ),
        );
        write(
            "lib/my_app/checkout.ex",
            concat!(
                "defmodule MyApp.Checkout do\n",
                "  alias MyApp.Orders\n",
                "  def checkout_order(attrs) do\n",
                "    Orders.create_elixir_order(attrs)\n",
                "  end\n",
                "end\n",
            ),
        );
        // C++ header + out-of-line method + caller
        write(
            "include/order_service.hpp",
            concat!(
                "namespace billing {\n",
                "class OrderService {\n",
                "public:\n",
                "    int create(int id);\n",
                "};\n",
                "}\n",
            ),
        );
        write(
            "include/extra_types.hh",
            "struct ExtraMetric {\n    int count;\n};\n",
        );
        write(
            "src/order_service.cpp",
            concat!(
                "#include \"../include/order_service.hpp\"\n",
                "int billing::OrderService::create(int id) {\n",
                "    return id + 1;\n",
                "}\n",
            ),
        );
        write(
            "src/main.cpp",
            concat!(
                "#include \"../include/order_service.hpp\"\n",
                "int run_cpp_order(billing::OrderService& svc) {\n",
                "    return svc.create(7);\n",
                "}\n",
            ),
        );
        // Bazel BUILD & .bzl + CMake
        write(
            "pkg/BUILD.bazel",
            concat!(
                "load(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_test\")\n\n",
                "rust_library(\n",
                "    name = \"pkg_lib\",\n",
                "    srcs = [\"src/lib.rs\"],\n",
                ")\n\n",
                "rust_test(\n",
                "    name = \"unit_test\",\n",
                "    deps = [\":pkg_lib\"],\n",
                ")\n",
            ),
        );
        write(
            "CMakeLists.txt",
            concat!(
                "cmake_minimum_required(VERSION 3.22)\n",
                "project(OrderSuite)\n",
                "add_library(order_engine STATIC src/order_service.cpp)\n",
            ),
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // Bazel label lookup hits the exact target chunk as `Source::Code`.
        let bazel_rank = rank(&workspace, "//pkg:unit_test", &opts).unwrap();
        assert_eq!(bazel_rank.hits[0].source, Source::Code);
        assert_eq!(bazel_rank.hits[0].location.file, "pkg/BUILD.bazel");
        assert_eq!(bazel_rank.hits[0].name, "unit_test");

        // CMake target lookup hits as `Source::Code`.
        let cmake_rank = rank(&workspace, "order_engine", &opts).unwrap();
        assert_eq!(cmake_rank.hits[0].source, Source::Code);
        assert_eq!(cmake_rank.hits[0].location.file, "CMakeLists.txt");

        let index = Index::open(&workspace).unwrap();
        let trace_query = |q: &str| {
            let ranked = rank_with_routes_and_seeds(&workspace, q, &opts, true).unwrap();
            let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
            trace_for_lookup(&index, q, &merged, &ranked.route_handlers, true)
        };

        if justless_syntax::polyglot::Grammar::Zig.is_available() {
            let zig_rank = rank(&workspace, "create_zig_order", &opts).unwrap();
            assert_eq!(zig_rank.hits[0].source, Source::Code);
            assert_eq!(zig_rank.hits[0].location.file, "src/orders.zig");
            let zig_paths = trace_query("how does run_zig_order connect to create_zig_order?");
            assert!(!zig_paths.is_empty(), "expected Zig call graph path");
            assert!(zig_paths[0].directed, "{zig_paths:?}");
            assert_eq!(zig_paths[0].start.language, Some("Zig"));
            assert_eq!(zig_paths[0].end.language, Some("Zig"));
            assert_eq!(zig_paths[0].start.name, "run_zig_order");
            assert_eq!(zig_paths[0].end.name, "create_zig_order");
        }

        if justless_syntax::polyglot::Grammar::Elixir.is_available() {
            let ex_rank = rank(&workspace, "MyApp.Orders", &opts).unwrap();
            assert_eq!(ex_rank.hits[0].source, Source::Code);
            assert_eq!(ex_rank.hits[0].location.file, "lib/my_app/orders.ex");
            let ex_paths = trace_query("how does checkout_order connect to create_elixir_order?");
            assert!(!ex_paths.is_empty(), "expected Elixir call graph path");
            assert!(ex_paths[0].directed, "{ex_paths:?}");
            assert_eq!(ex_paths[0].start.language, Some("Elixir"));
            assert_eq!(ex_paths[0].end.language, Some("Elixir"));
            assert_eq!(ex_paths[0].start.name, "MyApp.Checkout::checkout_order");
            assert_eq!(ex_paths[0].end.name, "MyApp.Orders::create_elixir_order");
        }

        if justless_syntax::polyglot::Grammar::Cpp.is_available() {
            let hh_rank = rank(&workspace, "ExtraMetric", &opts).unwrap();
            assert_eq!(hh_rank.hits[0].source, Source::Code);
            assert_eq!(hh_rank.hits[0].location.file, "include/extra_types.hh");

            let cpp_rank = rank(&workspace, "OrderService::create", &opts).unwrap();
            assert_eq!(cpp_rank.hits[0].source, Source::Code);
            assert!(
                cpp_rank
                    .hits
                    .iter()
                    .take(2)
                    .any(|h| h.location.file == "src/order_service.cpp"
                        && h.name == "billing::OrderService::create"),
                "expected C++ method definition in top 2: {:?}",
                cpp_rank
                    .hits
                    .iter()
                    .map(|h| (&h.location.file, &h.name))
                    .collect::<Vec<_>>()
            );
            let cpp_paths = trace_query("how does run_cpp_order connect to OrderService::create?");
            assert!(!cpp_paths.is_empty(), "expected C++ call graph path");
            assert!(cpp_paths[0].directed, "{cpp_paths:?}");
            assert_eq!(cpp_paths[0].start.language, Some("C++"));
            assert_eq!(cpp_paths[0].end.language, Some("C++"));
            assert_eq!(cpp_paths[0].start.name, "run_cpp_order");
            assert!(
                cpp_paths[0].end.name.ends_with("OrderService::create"),
                "{cpp_paths:?}"
            );
        }
    }

    #[test]
    fn wave35_lookup_k8s_makefile_package_json_and_secret_safety_warm_cold() {
        assert_eq!(LOOKUP_VERSION, 9);

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };

        let canary_b64 = ["c2Vj", "cmV0", "X2Nh", "bmFy", "eV92", "YWx1", "ZQ=="].concat();
        let canary_val = "canary_x9k2_m4p7_val";
        let tfvars_val = "canary_tfvars_9z3q_4k2m";
        let tfstate_val = "canary_tfstate_val_8p1r";
        let dyn_val = format!("{}_{}", "ghp", "A".repeat(36));

        write(
            "k8s/billing.yaml",
            &format!(
                concat!(
                    "apiVersion: apps/v1\n",
                    "kind: Deployment\n",
                    "metadata:\n",
                    "  name: billing-api\n",
                    "  namespace: prod\n",
                    "spec:\n",
                    "  replicas: 3\n",
                    "  template:\n",
                    "    spec:\n",
                    "      containers:\n",
                    "        - name: billing-worker\n",
                    "          image: ghcr.io/acme/billing-api:1.4\n",
                    "          ports:\n",
                    "            - containerPort: 8080\n",
                    "---\n",
                    "apiVersion: networking.k8s.io/v1\n",
                    "kind: Ingress\n",
                    "metadata:\n",
                    "  name: billing-ingress\n",
                    "  namespace: prod\n",
                    "spec:\n",
                    "  rules:\n",
                    "    - host: api.acme.test\n",
                    "      http:\n",
                    "        paths:\n",
                    "          - path: /api/orders\n",
                    "            pathType: Prefix\n",
                    "---\n",
                    "apiVersion: v1\n",
                    "kind: Secret\n",
                    "metadata:\n",
                    "  name: billing-db-creds\n",
                    "  namespace: prod\n",
                    "type: Opaque\n",
                    "data:\n",
                    "  DATABASE_URL: {b64}\n",
                    "stringData:\n",
                    "  API_KEY: {plain}\n",
                    "  GH_TOKEN: {tok}\n",
                ),
                b64 = canary_b64,
                plain = canary_val,
                tok = dyn_val,
            ),
        );
        write(
            "Makefile",
            concat!(
                "REGISTRY ?= ghcr.io/acme\n",
                ".PHONY: build test-integration docker-build\n\n",
                "build:\n",
                "\tcargo build --release\n\n",
                "test-integration: build\n",
                "\tcargo test --test integration\n\n",
                "docker-build:\n",
                "\tdocker build -t $(REGISTRY)/billing-api .\n",
            ),
        );
        write(
            "package.json",
            r#"{
  "name": "@acme/billing-web",
  "version": "1.2.0",
  "workspaces": [
    "packages/*",
    "apps/*"
  ],
  "exports": {
    ".": "./dist/index.mjs",
    "./client": "./dist/client.mjs"
  },
  "scripts": {
    "build": "vite build",
    "test:e2e": "playwright test"
  }
}
"#,
        );
        write(
            "package-lock.json",
            "{\n  \"name\": \"lock\",\n  \"packages\": { \"docker-build\": {} }\n}\n",
        );
        write(
            "infra/main.tf",
            "resource \"aws_s3_bucket\" \"billing_archive\" {\n  bucket = \"acme-billing\"\n}\n\nvariable \"env_name\" {\n  default = \"prod\"\n}\n",
        );
        write(
            "infra/prod.tfvars",
            &format!("{}_word = \"{tfvars_val}\"\n", "db_pass"),
        );
        write(
            "terraform.tfstate",
            &format!("{{\"serial\": 1, \"outputs\": {{\"val\": \"{tfstate_val}\"}}}}\n"),
        );
        write(".env", &format!("API_TOKEN={dyn_val}\n"));

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };

        // 1. K8s Deployment & Ingress queries hit the exact manifest documents!
        let deploy_rank = rank(&workspace, "k8s deployment billing-api", &opts).unwrap();
        assert_eq!(deploy_rank.hits[0].location.file, "k8s/billing.yaml");
        assert_eq!(deploy_rank.hits[0].kind, "deployment");
        assert_eq!(deploy_rank.hits[0].name, "prod/billing-api");

        let ingress_rank = rank(&workspace, "ingress /api/orders", &opts).unwrap();
        assert_eq!(ingress_rank.hits[0].location.file, "k8s/billing.yaml");
        assert_eq!(ingress_rank.hits[0].kind, "ingress");
        assert_eq!(ingress_rank.hits[0].name, "prod/billing-ingress");

        // 2. K8s Secret: key name hits metadata-only chunk, ZERO secret values ever appear or match!
        let sec_key_rank = rank(&workspace, "billing-db-creds DATABASE_URL", &opts).unwrap();
        assert_eq!(sec_key_rank.hits[0].kind, "secret");
        assert_eq!(sec_key_rank.hits[0].name, "prod/billing-db-creds");
        let sec_rendered = render_text(&sec_key_rank, 4096);
        for forbidden in [canary_b64.as_str(), canary_val, &dyn_val] {
            assert!(
                !sec_rendered.contains(forbidden),
                "K8s secret value leaked into rendered lookup output:\n{sec_rendered}"
            );
        }
        for canary_query in [canary_val, tfvars_val, tfstate_val] {
            let r = rank(&workspace, canary_query, &opts).unwrap();
            assert!(
                r.hits.is_empty(),
                "secret value query `{canary_query}` must return zero hits, got: {:?}",
                r.hits.iter().map(|h| &h.location.file).collect::<Vec<_>>()
            );
        }

        // 3. Makefile target query hits exact `docker-build` target.
        let mk_rank = rank(&workspace, "makefile target docker-build", &opts).unwrap();
        assert_eq!(mk_rank.hits[0].source, Source::Code);
        assert_eq!(mk_rank.hits[0].location.file, "Makefile");
        assert_eq!(mk_rank.hits[0].kind, "target");
        assert_eq!(mk_rank.hits[0].name, "docker-build");

        // 4. package.json script query hits exact `scripts.test:e2e` and `scripts.build`.
        let e2e_rank = rank(&workspace, "package.json scripts.test:e2e", &opts).unwrap();
        assert_eq!(e2e_rank.hits[0].location.file, "package.json");
        assert_eq!(e2e_rank.hits[0].kind, "script");
        assert_eq!(e2e_rank.hits[0].name, "scripts.test:e2e");

        let build_rank = rank(&workspace, "package.json scripts.build", &opts).unwrap();
        assert_eq!(build_rank.hits[0].location.file, "package.json");
        assert_eq!(build_rank.hits[0].kind, "script");
        assert_eq!(build_rank.hits[0].name, "scripts.build");

        // 5. Warm vs cold parity after incremental edit to Makefile.
        write(
            "Makefile",
            concat!(
                "REGISTRY ?= ghcr.io/acme\n",
                ".PHONY: build release-image\n\n",
                "build:\n",
                "\tcargo build --release\n\n",
                "release-image:\n",
                "\tdocker build -t $(REGISTRY)/billing-api:v2 .\n",
            ),
        );
        let warm = rank(&workspace, "makefile target release-image", &opts).unwrap();
        let warm_text = render_text(&warm, 4096);
        assert_eq!(warm.hits[0].name, "release-image");
        fs::remove_dir_all(workspace.state.join("lookup")).unwrap();
        let cold = rank(&workspace, "makefile target release-image", &opts).unwrap();
        let cold_text = render_text(&cold, 4096);
        assert_eq!(warm_text, cold_text, "warm/cold parity mismatch");
    }

    #[test]
    fn wave35_lookup_graph_openapi_webhooks_proto_http_prisma_sql_and_nextjs_sveltekit() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };

        // Rust crate with `sqlx::query!` -> `purchase_orders`, plus webhook handler matching OpenAPI 3.1.
        write(
            "Cargo.toml",
            "[package]\nname = \"orders_svc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "pub mod repo;\npub mod handler;\npub mod webhooks;\n",
        );
        write(
            "src/repo.rs",
            concat!(
                "pub async fn load_purchase_orders() {\n",
                "    let _ = sqlx::query!(\"SELECT id FROM purchase_orders\");\n",
                "}\n",
            ),
        );
        write(
            "src/handler.rs",
            concat!(
                "use crate::repo::load_purchase_orders;\n",
                "pub async fn rust_orders_handler() {\n",
                "    load_purchase_orders().await;\n",
                "}\n",
            ),
        );
        write(
            "src/webhooks.rs",
            concat!(
                "pub struct OrderWebhookPayload { pub id: String }\n",
                "pub fn on_order_created_webhook(_p: OrderWebhookPayload) {}\n",
            ),
        );

        // OpenAPI 3.1 YAML with `webhooks` (`orderCreated`) + `/v1/grpc/orders/{id}`
        // matching Protobuf `google.api.http`.
        write(
            "api/openapi.yaml",
            concat!(
                "openapi: 3.1.0\n",
                "info:\n",
                "  title: Orders Webhooks & gRPC Gateway\n",
                "  version: 1.0.0\n",
                "paths:\n",
                "  /v1/grpc/orders/{id}:\n",
                "    get:\n",
                "      operationId: getGrpcOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "webhooks:\n",
                "  orderCreated:\n",
                "    post:\n",
                "      operationId: onOrderCreatedWebhook\n",
                "      requestBody:\n",
                "        content:\n",
                "          application/json:\n",
                "            schema:\n",
                "              $ref: '#/components/schemas/OrderWebhookPayload'\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "components:\n",
                "  schemas:\n",
                "    OrderWebhookPayload:\n",
                "      type: object\n",
            ),
        );
        // OpenAPI 3.1 JSON with reusable `components.pathItems` bound to `/api/orders/{id}`.
        write(
            "api/orders.openapi.json",
            r##"{
  "openapi": "3.1.0",
  "info": { "title": "Orders REST", "version": "1.0.0" },
  "paths": {
    "/api/orders/{id}": {
      "$ref": "#/components/pathItems/OrderById"
    }
  },
  "components": {
    "pathItems": {
      "OrderById": {
        "get": {
          "operationId": "getOrderById",
          "responses": {
            "200": {
              "description": "ok",
              "content": {
                "application/json": {
                  "schema": { "$ref": "#/components/schemas/OrderDto" }
                }
              }
            }
          }
        },
        "post": {
          "operationId": "updateOrderById",
          "responses": { "200": { "description": "ok" } }
        }
      }
    },
    "schemas": {
      "OrderDto": { "type": "object" }
    }
  }
}
"##,
        );

        // Protobuf with `google.api.http` REST route binding.
        write(
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "package acme.orders.v1;\n",
                "service OrderGrpcService {\n",
                "  rpc GetGrpcOrder(GetGrpcOrderReq) returns (GrpcOrder) {\n",
                "    option (google.api.http) = {\n",
                "      get: \"/v1/grpc/orders/{id}\"\n",
                "    };\n",
                "  }\n",
                "}\n",
                "message GetGrpcOrderReq { string id = 1; }\n",
                "message GrpcOrder { string id = 1; }\n",
            ),
        );

        // SQL schema + Prisma `@@map("purchase_orders")` (different model name `OrderRecord`!).
        write(
            "db/schema.sql",
            "CREATE TABLE purchase_orders (id INT PRIMARY KEY, total INT);\n",
        );
        write(
            "prisma/schema.prisma",
            concat!(
                "model OrderRecord {\n",
                "  id Int @id\n",
                "  @@map(\"purchase_orders\")\n",
                "}\n",
            ),
        );

        // TypeScript ORM, Next.js App Router, SvelteKit `+server.ts`, and frontend callers.
        write(
            "src/orders.ts",
            concat!(
                "export function listOrdersOrm(db: any) {\n",
                "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                "}\n",
            ),
        );
        write(
            "src/app/(shop)/api/orders/[id]/route.ts",
            concat!(
                "export async function GET(req: Request) { return Response.json({}); }\n",
                "export async function POST(req: Request) { return Response.json({}); }\n",
            ),
        );
        write(
            "src/routes/(shop)/api/items/[id]/+server.ts",
            "export async function GET() { return Response.json({}); }\n",
        );
        write(
            "src/web/client.ts",
            concat!(
                "export async function fetchOrderNext(id: string) {\n",
                "  return fetch(`/api/orders/${id}`);\n",
                "}\n",
                "export async function fetchItemSvelte(id: string) {\n",
                "  return fetch(`/api/items/${id}`);\n",
                "}\n",
                "export async function fetchGrpcRest(id: string) {\n",
                "  return fetch(`/v1/grpc/orders/${id}`);\n",
                "}\n",
            ),
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 8,
            logs: false,
        };
        let index = Index::open(&workspace).unwrap();
        let overlay = graph::GraphOverlay::build(&workspace, &index);
        let run_graph = |q: &str| {
            let ranked = rank_with_routes_and_seeds(&workspace, q, &opts, true).unwrap();
            let merged = merge_graph_seeds(&ranked.ranking.hits, &ranked.graph_seeds);
            let paths = trace_for_lookup_with_overlay(
                &index,
                &overlay,
                q,
                &merged,
                &ranked.route_handlers,
                true,
            );
            (ranked.ranking, paths)
        };

        // 1. OpenAPI 3.1 `webhooks` (`orderCreated`) links Rust handler -> webhook endpoint -> schema!
        let (wh_rank, wh_paths) = run_graph("openapi webhook orderCreated");
        assert!(
            wh_rank
                .hits
                .iter()
                .any(|h| h.location.file == "api/openapi.yaml"
                    && h.name == "onOrderCreatedWebhook"),
            "missing webhook hit via event name `orderCreated`: {:?}",
            wh_rank.hits.iter().map(|h| (&h.location.file, &h.name)).collect::<Vec<_>>()
        );
        let wh_rendered = graph::render_section(&wh_paths, true, 8192);
        assert!(
            wh_rendered.contains("onOrderCreatedWebhook")
                && wh_rendered.contains("OrderWebhookPayload")
                && wh_rendered.contains("on_order_created_webhook"),
            "expected webhook handler <-> OpenAPI webhook <-> schema path:\n{wh_rendered}"
        );

        // 2. Protobuf `google.api.http` REST route connects gRPC RPC <-> OpenAPI (and REST caller when TS available)!
        let (grpc_rank, grpc_paths) = run_graph("GET /v1/grpc/orders/{id}");
        assert!(
            grpc_rank
                .hits
                .iter()
                .any(|h| h.location.file == "proto/orders.proto"
                    && h.name == "OrderGrpcService::GetGrpcOrder"),
            "missing Protobuf RPC hit for google.api.http route: {:?}",
            grpc_rank
                .hits
                .iter()
                .map(|h| (&h.location.file, &h.name))
                .collect::<Vec<_>>()
        );
        let grpc_rendered = graph::render_section(&grpc_paths, true, 8192);
        assert!(
            grpc_rendered.contains("GetGrpcOrder") && grpc_rendered.contains("getGrpcOrder"),
            "expected Protobuf RPC <-> OpenAPI route path:\n{grpc_rendered}"
        );
        if Grammar::TypeScript.is_available() {
            assert!(
                grpc_rendered.contains("fetchGrpcRest"),
                "expected REST caller fetchGrpcRest <-> Protobuf RPC path:\n{grpc_rendered}"
            );
        }

        // 3. Prisma `@@map("purchase_orders")` + Rust `sqlx` + TS ORM -> SQL table `--graph`!
        if Grammar::Sql.is_available() {
            let (_, sql_paths) = run_graph("purchase_orders table rust handler");
            let sql_rendered = graph::render_section(&sql_paths, true, 8192);
            assert!(
                sql_rendered.contains("purchase_orders")
                    && sql_rendered.contains("load_purchase_orders")
                    && sql_rendered.contains("rust_orders_handler"),
                "expected Rust handler -> sqlx repo -> purchase_orders path:\n{sql_rendered}"
            );
            assert!(
                sql_rendered.contains("OrderRecord") || {
                    let (_, p_paths) =
                        run_graph("how does OrderRecord connect to purchase_orders?");
                    p_paths.iter().any(|p| {
                        p.directed
                            && p.start.name == "OrderRecord"
                            && p.end.name == "purchase_orders"
                    })
                },
                "expected Prisma @@map OrderRecord -> purchase_orders path:\n{sql_rendered}"
            );
            if Grammar::TypeScript.is_available() {
                let (_, orm_paths) =
                    run_graph("how does listOrdersOrm connect to purchase_orders?");
                assert!(
                    orm_paths.iter().any(|p| p.directed
                        && p.start.name == "listOrdersOrm"
                        && p.end.name == "purchase_orders"),
                    "expected TS ORM -> purchase_orders path: {orm_paths:?}"
                );
            }
        }

        // 4. Next.js App Router & SvelteKit `--graph` route queries!
        if Grammar::TypeScript.is_available() {
            let (_, next_paths) = run_graph("GET /api/orders/{id}");
            let next_rendered = graph::render_section(&next_paths, true, 8192);
            assert!(
                next_rendered.contains("fetchOrderNext")
                    && next_rendered.contains("route.ts")
                    && next_rendered.contains("getOrderById"),
                "expected Next.js fetch <-> route.ts GET <-> OpenAPI pathItem path:\n{next_rendered}"
            );
            assert!(
                !next_rendered.contains("updateOrderById"),
                "mismatched POST handler must not pollute GET /api/orders/{{id}} graph:\n{next_rendered}"
            );

            let (_, sk_paths) = run_graph("GET /api/items/{id}");
            let sk_rendered = graph::render_section(&sk_paths, true, 8192);
            assert!(
                sk_rendered.contains("fetchItemSvelte") && sk_rendered.contains("+server.ts"),
                "expected SvelteKit fetch <-> +server.ts GET path:\n{sk_rendered}"
            );
        }
    }

    #[test]
    fn lookup_blocks_compact_k8s_json_flow_yaml_makefile_and_hcl_secret_leaks() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        };

        let s_json_small = "xk91_alpha_val";
        let s_json_big = "xk92_bravo_val";
        let s_json_name = "xk93_charlie_val";
        let s_json_type = "xk99_delta_val";
        let s_flow_yaml = "xk94_echo_val";
        let s_mk_qeq = ["Prod", "Secret99!x"].concat();
        let s_mk_qeq_uniq = "xk95_foxtrot_val";
        let s_mk_multi = "hunter2";
        let s_tf_var = "xk96_golf_val";
        let s_tf_local = "xk97_hotel_val";
        let s_tf_res = "xk98_india_val";

        write(
            "k8s/compact.json",
            &format!(
                "{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{{\"name\":\"compact-creds\",\"namespace\":\"prod\"}},\"data\":{{\"DB_PASS\":\"{s_json_small}\"}}}}\n"
            ),
        );
        write(
            "k8s/big-compact.json",
            &format!(
                "{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{{\"name\":\"big-creds\",\"namespace\":\"prod\"}},\"data\":{{\"BIG_KEY\":\"{s_json_big}_{}\"}}}}\n",
                "Q".repeat(260)
            ),
        );
        write(
            "k8s/pretty.json",
            &format!(
                concat!(
                    "{{\n",
                    "  \"apiVersion\": \"v1\",\n",
                    "  \"kind\": \"Secret\",\n",
                    "  \"metadata\": {{\n",
                    "    \"name\": \"pretty-creds\",\n",
                    "    \"namespace\": \"prod\"\n",
                    "  }},\n",
                    "  \"data\": {{\n",
                    "    \"name\": \"{val}\",\n",
                    "    \"type\": \"{ty}\"\n",
                    "  }}\n",
                    "}}\n",
                ),
                val = s_json_name,
                ty = s_json_type,
            ),
        );
        write(
            "k8s/flow.yaml",
            &format!(
                "{{ apiVersion: v1, kind: Secret, metadata: {{ name: flow-creds, namespace: prod }}, data: {{ FLOW_TOKEN: {s_flow_yaml} }} }}\n"
            ),
        );
        write(
            "Makefile",
            &format!(
                concat!(
                    "REGISTRY ?= ghcr.io/acme\n",
                    "API_TOKEN ?= {qeq}\n",
                    "SECOND_TOKEN ?= {qeq_uniq}\n",
                    "DB_PASSWORD := \\\n",
                    "\t{multi}\n",
                    "build:\n",
                    "\tcargo build\n",
                ),
                qeq = s_mk_qeq,
                qeq_uniq = s_mk_qeq_uniq,
                multi = s_mk_multi,
            ),
        );
        write(
            "infra/main.tf",
            &format!(
                concat!(
                    "variable \"db_password\" {{\n",
                    "  type    = string\n",
                    "  default = \"{tf_var}\"\n",
                    "}}\n",
                    "locals {{\n",
                    "  api_token = \"{tf_local}\"\n",
                    "  region    = \"us-east-1\"\n",
                    "}}\n",
                    "resource \"aws_db_instance\" \"orders\" {{\n",
                    "  engine   = \"postgres\"\n",
                    "  password = \"{tf_res}\"\n",
                    "}}\n",
                ),
                tf_var = s_tf_var,
                tf_local = s_tf_local,
                tf_res = s_tf_res,
            ),
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let opts = Options {
            limit: 10,
            logs: false,
        };

        let unique_secrets = [
            s_json_small,
            s_json_big,
            s_json_name,
            s_json_type,
            s_flow_yaml,
            s_mk_qeq_uniq,
            s_mk_multi,
            s_tf_var,
            s_tf_local,
            s_tf_res,
        ];
        let all_secrets = [
            s_json_small,
            s_json_big,
            s_json_name,
            s_json_type,
            s_flow_yaml,
            s_mk_qeq.as_str(),
            s_mk_qeq_uniq,
            s_mk_multi,
            s_tf_var,
            s_tf_local,
            s_tf_res,
        ];

        // 1. Direct search for any unique secret value returns ZERO hits.
        for secret in unique_secrets {
            let r = rank(&workspace, secret, &opts).unwrap();
            assert!(
                r.hits.is_empty(),
                "secret value `{secret}` must return zero lookup hits, got: {:?}",
                r.hits.iter().map(|h| &h.location.file).collect::<Vec<_>>()
            );
        }
        // Conditional Makefile token value must never hit `Makefile` or leak into output.
        let mk_qeq_rank = rank(&workspace, &s_mk_qeq, &opts).unwrap();
        assert!(
            !mk_qeq_rank
                .hits
                .iter()
                .any(|h| h.location.file == "Makefile"),
            "Makefile `?=` credential var must not match `{s_mk_qeq}`: {:?}",
            mk_qeq_rank
                .hits
                .iter()
                .map(|h| &h.location.file)
                .collect::<Vec<_>>()
        );
        assert!(!render_text(&mk_qeq_rank, 8192).contains(&s_mk_qeq));

        // 2. Searching by metadata / variable / key name finds the right places WITHOUT leaking values in stdout!
        for query in [
            "compact-creds DB_PASS",
            "big-creds BIG_KEY",
            "pretty-creds",
            "flow-creds FLOW_TOKEN",
            "Makefile API_TOKEN DB_PASSWORD",
            "db_password api_token aws_db_instance",
        ] {
            let r = rank(&workspace, query, &opts).unwrap();
            assert!(!r.hits.is_empty(), "expected hits for `{query}`");
            let rendered = render_text(&r, 8192);
            for secret in all_secrets {
                assert!(
                    !rendered.contains(secret),
                    "secret `{secret}` leaked into lookup output for `{query}`:\n{rendered}"
                );
            }
        }
    }
}
