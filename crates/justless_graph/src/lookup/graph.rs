//! Bounded code-graph path traversal for `justless lookup --graph` and
//! natural-language relational queries ("how does X connect to Y?").

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use crate::context::{
    edge_relationship, is_trait_dispatch_edge, parent_rust_trait, rust_trait_methods,
};
use crate::index::{Definition, Edge, Index};
use crate::map;
use justless_core::workspace::Workspace;
use justless_syntax::rust_syntax::Kind;

use super::tokens::{self, Question};
use super::{Hit, Source};

/// Maximum graph traversal hops for connecting candidate symbols.
const MAX_HOPS: usize = 5;
/// Maximum candidate endpoints evaluated on each side of a relational query.
const MAX_SIDE_CANDIDATES: usize = 6;
/// Maximum distinct connecting paths returned in a single lookup response.
const MAX_PATHS: usize = 3;
/// Incoming edge count above which a symbol is treated as an ultra-high-degree
/// infrastructure hub (e.g. `Workspace`, `Location`) and excluded as an
/// intermediate reverse-bridge node.
const MEGA_HUB_IN_DEGREE: usize = 64;
/// Incoming edge count above which an intermediate node incurs a soft generic
/// hub penalty so lower-degree domain bridges win.
const SOFT_HUB_IN_DEGREE: usize = 16;
/// Universal utility / context / error type names discouraged as intermediate
/// bridge nodes even in smaller repositories.
const GENERIC_BRIDGE_NAMES: &[&str] = &[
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

fn is_generic_bridge_name(tail: &str) -> bool {
    GENERIC_BRIDGE_NAMES.contains(&tail)
}

static RELATIONAL_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\bconnect(?:s|ed|ing)?\b.+\b(?:to|with|into|and)\b",
        r"(?i)\b(?:connection|path|flow|links?|relationship|chain|bridge)\s+between\b.+\band\b",
        r"(?i)\b(?:connection|path|flow)\s+between\b",
        r"(?i)\b(?:path|flow)\s+from\b.+\b(?:to|into)\b",
        r"(?i)\bhow\s+(?:does|do|did|can)\b.+\breach(?:es)?\b",
        r"(?i)\bhow\s+(?:does|do|did|can)\b.+\b(?:flow|flows|lead|leads|talk|talks|interact|interacts|get|gets)\b.+\b(?:to|with|into)\b",
        r"(?i)\btrace\b.+\b(?:to|into)\b",
        r"(?i)(?:\bwhat\s+links\b|\blinks\b.+\b(?:and|to|with)\b)",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("relational pattern"))
    .collect()
});

static CLAUSE_SPLITTERS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\bbetween\s+(.+?)\s+and\s+(.+)",
        r"(?i)\bfrom\s+(.+?)\s+(?:to|into)\s+(.+)",
        r"(?i)(.+?)\bconnect(?:s|ed|ing)?\s+(?:to|with|into)\s+(.+)",
        r"(?i)\bconnect(?:s|ed|ing)?\s+(.+?)\s+(?:and|with|to|into)\s+(.+)",
        r"(?i)(.+?)\breach(?:es)?\s+(.+)",
        r"(?i)\btrace\s+(.+?)\s+(?:to|into)\s+(.+)",
        r"(?i)(.+?)\blinks?\s+(?:to|with)\s+(.+)",
        r"(?i)\blinks?\s+(.+?)\s+(?:and|with|to)\s+(.+)",
        r"(?i)(.+?)\b(?:flow|flows|lead|leads|talk|talks|interact|interacts|get|gets)\s+(?:to|with|into)\s+(.+)",
        r"(?i)(.+?)\s+(?:to|with|and|->|→)\s+(.+)",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("clause splitter"))
    .collect()
});

/// Words stripped from split clauses because they express the relational prompt
/// rather than a repository concept.
const RELATIONAL_NOISE: &[&str] = &[
    "connect",
    "connects",
    "connected",
    "connecting",
    "connection",
    "path",
    "flow",
    "flows",
    "trace",
    "reach",
    "reaches",
    "link",
    "links",
    "relationship",
    "chain",
    "bridge",
    "between",
    "show",
    "find",
    "explain",
];

#[derive(Clone, Debug)]
pub struct NodeInfo {
    pub name: String,
    pub qualified: String,
    pub kind: String,
    pub language: Option<&'static str>,
    pub file: String,
    pub start: usize,
    pub end: usize,
}

impl NodeInfo {
    fn from_def(index: &Index, id: usize) -> Self {
        let def = &index.definitions[id];
        let kind = if def.test {
            "test".to_owned()
        } else {
            def.kind.clone()
        };
        let language = if Path::new(&def.location.file)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            Some("Rust")
        } else {
            index
                .grammar(&def.location.file)
                .map(|g| g.name())
                .or_else(|| index.idl_language(&def.location.file).map(|l| l.name()))
                .or_else(|| map::language(&def.location.file))
        };
        Self {
            name: map::name(def).to_owned(),
            qualified: def.qualified.clone(),
            kind,
            language,
            file: def.location.file.clone(),
            start: def.location.start,
            end: def.location.end,
        }
    }

    fn location(&self) -> String {
        if self.start == self.end {
            format!("{}:{}", self.file, self.start)
        } else {
            format!("{}:{}-{}", self.file, self.start, self.end)
        }
    }

    fn label(&self, show_language: bool) -> String {
        if self.kind == "file" {
            return format!("{} [file]", self.location());
        }
        if show_language && let Some(lang) = self.language {
            return format!("{} [{} · {lang}] {}", self.name, self.kind, self.location());
        }
        format!("{} [{}] {}", self.name, self.kind, self.location())
    }

    fn to_json(&self) -> Value {
        let mut value = json!({
            "name": self.name,
            "qualified": self.qualified,
            "kind": self.kind,
            "file": self.file,
            "start": self.start,
            "end": self.end,
        });
        if let Some(lang) = self.language {
            value["language"] = json!(lang);
        }
        value
    }
}

#[derive(Clone, Debug)]
pub struct StepInfo {
    pub reverse: bool,
    pub kind: &'static str,
    pub possible: bool,
    pub at: String,
    pub from: NodeInfo,
    pub to: NodeInfo,
}

#[derive(Clone, Debug)]
pub struct GraphPath {
    pub start: NodeInfo,
    pub end: NodeInfo,
    pub hops: usize,
    pub directed: bool,
    pub possible: bool,
    pub cross_language: bool,
    pub steps: Vec<StepInfo>,
    nodes: Vec<usize>,
    pair_score: f64,
    generic_hub_hops: u8,
}

use justless_core::view_util::contains_ascii_ci as contains_ascii_case_insensitive;

/// Every pattern in `RELATIONAL_PATTERNS` requires at least one of these ASCII
/// substrings, so ordinary queries reject in nanoseconds without compiling any regex.
const RELATIONAL_TRIGGERS: &[&[u8]] =
    &[b"connect", b"between", b"from", b"how", b"trace", b"links"];

/// Whether a natural-language question asks how two concepts connect in the
/// code graph. Carefully scoped so ordinary factual questions like "where are
/// retries configured?" or "connection reset" do not trigger graph loading.
pub fn is_relational_question(question: &str) -> bool {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if !RELATIONAL_TRIGGERS
        .iter()
        .any(|trigger| contains_ascii_case_insensitive(bytes, trigger))
    {
        return false;
    }
    RELATIONAL_PATTERNS
        .iter()
        .any(|pattern| pattern.is_match(trimmed))
}

fn clean_clause(raw: &str) -> String {
    let mut kept = Vec::new();
    for piece in raw.split_whitespace() {
        let trimmed = piece.trim_matches(|ch: char| {
            matches!(
                ch,
                '?' | '!' | '.' | ',' | ';' | ':' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
            )
        });
        if trimmed.is_empty() {
            continue;
        }
        if tokens::STOPWORDS
            .iter()
            .any(|word| trimmed.eq_ignore_ascii_case(word))
            || RELATIONAL_NOISE
                .iter()
                .any(|word| trimmed.eq_ignore_ascii_case(word))
        {
            continue;
        }
        kept.push(trimmed);
    }
    kept.join(" ")
}

fn split_relational_clauses(question: &str) -> Option<(String, String)> {
    let trimmed = question.trim().trim_end_matches(['?', '!', '.', ',']);
    for splitter in CLAUSE_SPLITTERS.iter() {
        let Some(captures) = splitter.captures(trimmed) else {
            continue;
        };
        let left = clean_clause(captures.get(1)?.as_str());
        let right = clean_clause(captures.get(2)?.as_str());
        if !left.is_empty()
            && !right.is_empty()
            && Question::parse(&left).is_some()
            && Question::parse(&right).is_some()
        {
            return Some((left, right));
        }
    }
    None
}

/// Opens the workspace index and traces shortest connecting paths for ranked
/// code symbols. Callers must invoke this only when `--graph` is set or
/// [`is_relational_question`] returns true.
pub fn trace(workspace: &Workspace, question: &str, hits: &[Hit]) -> Result<Vec<GraphPath>> {
    let index = Index::open(workspace)?;
    Ok(trace_in(&index, question, hits))
}

fn kind_rank(kind: Kind) -> u8 {
    match kind {
        Kind::Route => 0,
        Kind::Data => 1,
        Kind::Call | Kind::Method => 2,
        Kind::Import => 3,
        Kind::Reference => 4,
    }
}

/// Resolves a ranked code `Hit` to the most specific definition in `index`.
pub(super) fn hit_definition(index: &Index, hit: &Hit) -> Option<usize> {
    if hit.source != Source::Code {
        return None;
    }
    let candidates = index.at(&hit.location);
    if candidates.is_empty() {
        return None;
    }
    let hit_compact = tokens::compact_ident(&hit.name);
    let mut scratch = String::new();
    candidates.into_iter().min_by_key(|&id| {
        let def = &index.definitions[id];
        let exact_span =
            def.location.start == hit.location.start && def.location.end == hit.location.end;
        let short_name = map::name(def);
        let tail = short_name.rsplit("::").next().unwrap_or(short_name);
        let name_match = short_name == hit.name
            || tail == hit.name
            || (!hit_compact.is_empty() && {
                tokens::compact_ident_into(tail, &mut scratch);
                scratch == hit_compact
            });
        let kind_match = def.kind == hit.kind || (def.test && hit.kind == "test");
        let is_container = matches!(def.kind.as_str(), "file" | "module");
        let span_len = def.location.end.saturating_sub(def.location.start);
        (
            !exact_span,
            !name_match,
            !kind_match,
            is_container,
            span_len,
            id,
        )
    })
}

fn fill_text_terms(text: &str, tokenizer: &mut tokens::Tokenizer, set: &mut BTreeSet<String>) {
    set.clear();
    tokens::words(text, |_, word| {
        tokenizer.word(word, |token| {
            if !set.contains(token) {
                set.insert(token.to_owned());
            }
        });
    });
    tokens::qualified(text, |_, _, token| {
        if !set.contains(token) {
            set.insert(token.to_owned());
        }
    });
}

fn text_terms(text: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let mut tokenizer = tokens::Tokenizer::default();
    fill_text_terms(text, &mut tokenizer, &mut set);
    set
}

fn clause_words(clause: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut scratch = String::new();
    tokens::words(clause, |_, word| {
        tokens::compact_ident_into(word, &mut scratch);
        if !scratch.is_empty() && !out.iter().any(|seen: &String| seen == &scratch) {
            out.push(scratch.clone());
        }
    });
    out
}

fn direct_symbol_matches(index: &Index, clause: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut target = String::new();
    let mut scratch = String::new();
    for piece in clause.split_whitespace() {
        let clean = piece.trim_matches(|ch: char| {
            matches!(
                ch,
                '?' | '!' | '.' | ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']'
            )
        });
        if clean.len() < 2 {
            continue;
        }
        if let Ok(id) = index.select(clean) {
            if !found.contains(&id) {
                found.push(id);
            }
            continue;
        }
        tokens::compact_ident_into(clean, &mut target);
        if target.len() < 3 {
            continue;
        }
        let mut exact = Vec::new();
        for (id, def) in index.definitions.iter().enumerate() {
            if def.kind == "file" || def.test {
                continue;
            }
            let short = map::name(def);
            let tail = short.rsplit("::").next().unwrap_or(short);
            tokens::compact_ident_into(tail, &mut scratch);
            let matched = scratch == target
                || (tail.len() != short.len() && {
                    tokens::compact_ident_into(short, &mut scratch);
                    scratch == target
                });
            if matched {
                exact.push(id);
            }
        }
        if (1..=4).contains(&exact.len()) {
            for id in exact {
                if !found.contains(&id) {
                    found.push(id);
                }
            }
        }
    }
    found
}

/// Reusable scratch buffers for scoring a definition against both relational
/// clauses without re-tokenizing its name or path.
#[derive(Default)]
struct DefSignals {
    tokenizer: tokens::Tokenizer,
    tail_compact: String,
    short_compact: String,
    file_stem: String,
    name_terms: BTreeSet<String>,
    file_terms: BTreeSet<String>,
}

impl DefSignals {
    fn prepare(&mut self, def: &Definition) {
        let short_name = map::name(def);
        let tail = short_name.rsplit("::").next().unwrap_or(short_name);
        tokens::compact_ident_into(tail, &mut self.tail_compact);
        tokens::compact_ident_into(short_name, &mut self.short_compact);
        self.file_stem.clear();
        if let Some(stem) = std::path::Path::new(&def.location.file)
            .file_stem()
            .and_then(|s| s.to_str())
        {
            tokens::compact_ident_into(stem, &mut self.file_stem);
        }
        fill_text_terms(short_name, &mut self.tokenizer, &mut self.name_terms);
        fill_text_terms(
            &def.location.file,
            &mut self.tokenizer,
            &mut self.file_terms,
        );
    }

    fn score(
        &self,
        def: &Definition,
        clause_terms: &BTreeSet<String>,
        exclusive_terms: &BTreeSet<&str>,
        raw_words: &[String],
        hit_rank: Option<usize>,
    ) -> f64 {
        let mut score = 0.0;
        for word in raw_words {
            if *word == self.tail_compact || *word == self.short_compact {
                score += 12.0;
            } else if !self.file_stem.is_empty() && *word == self.file_stem {
                score += 6.0;
            }
        }
        for term in clause_terms {
            let exclusive = exclusive_terms.contains(term.as_str());
            if self.name_terms.contains(term) {
                score += if exclusive { 5.0 } else { 1.5 };
            }
            if self.file_terms.contains(term) {
                score += if exclusive { 3.0 } else { 1.0 };
            }
        }
        if score > 0.0 {
            if def.test {
                score *= 0.6;
            }
            if def.kind == "file" {
                score *= 0.5;
            }
            if let Some(rank) = hit_rank {
                score += 0.5 / (1.0 + rank as f64);
            }
        }
        score
    }
}

/// Picks up to `limit` top-scoring candidate definitions, preferring distinct
/// files before taking second symbols from an already-represented file.
fn pick_diverse(index: &Index, mut scored: Vec<(usize, f64)>, limit: usize) -> Vec<(usize, f64)> {
    scored.sort_by(|&(a_id, a_score), &(b_id, b_score)| {
        b_score
            .total_cmp(&a_score)
            .then_with(|| {
                index.definitions[a_id]
                    .test
                    .cmp(&index.definitions[b_id].test)
            })
            .then_with(|| {
                index.definitions[a_id]
                    .location
                    .cmp(&index.definitions[b_id].location)
            })
            .then(a_id.cmp(&b_id))
    });
    let mut picked = Vec::new();
    let mut seen_files = BTreeSet::new();
    let mut overflow = Vec::new();
    for item in scored {
        let def = &index.definitions[item.0];
        let file = def.location.file.as_str();
        if def.kind != "file" && !def.test && seen_files.insert(file) {
            picked.push(item);
            if picked.len() == limit {
                return picked;
            }
        } else {
            overflow.push(item);
        }
    }
    for item in overflow {
        picked.push(item);
        if picked.len() == limit {
            break;
        }
    }
    picked
}

/// `(hub_penalty_hops, inferred, file_hops, reverses, hops, intermediate_degree_sum)`
type PathCost = (u8, u8, u8, u8, u8, u16);
type HeapItem = Reverse<(PathCost, usize)>;

/// Dense generation-stamped Dijkstra scratch buffers reused across all endpoint
/// pair searches in [`trace_in`], avoiding per-search `BTreeMap` and per-node
/// adjacency `Vec` allocations.
struct SearchScratch<'a> {
    seen_epoch: Vec<u32>,
    epoch: u32,
    best_cost: Vec<PathCost>,
    prev: Vec<Option<(usize, &'a Edge, bool)>>,
    heap: BinaryHeap<HeapItem>,
    edges_buf: Vec<&'a Edge>,
    neighbors_buf: Vec<(usize, &'a Edge, bool)>,
    in_deg: Vec<u32>,
    mega_hub: Vec<bool>,
    generic_hub: Vec<bool>,
}

impl<'a> SearchScratch<'a> {
    fn new(index: &Index) -> Self {
        let node_count = index.definitions.len();
        let mut in_deg = Vec::with_capacity(node_count);
        let mut mega_hub = Vec::with_capacity(node_count);
        let mut generic_hub = Vec::with_capacity(node_count);
        for (id, def) in index.definitions.iter().enumerate() {
            let deg = index.incoming(id).count();
            in_deg.push(deg.min(u32::MAX as usize) as u32);
            let is_mega = deg > MEGA_HUB_IN_DEGREE
                || (node_count >= 40 && deg >= 16 && deg.saturating_mul(5) >= node_count);
            mega_hub.push(is_mega);
            let short = map::name(def);
            let tail = short.rsplit("::").next().unwrap_or(short);
            let is_generic =
                is_mega || deg > SOFT_HUB_IN_DEGREE || (deg >= 4 && is_generic_bridge_name(tail));
            generic_hub.push(is_generic);
        }
        Self {
            seen_epoch: vec![0; node_count],
            epoch: 0,
            best_cost: vec![(0, 0, 0, 0, 0, 0); node_count],
            prev: vec![None; node_count],
            heap: BinaryHeap::with_capacity(64),
            edges_buf: Vec::with_capacity(32),
            neighbors_buf: Vec::with_capacity(32),
            in_deg,
            mega_hub,
            generic_hub,
        }
    }

    fn next_epoch(&mut self) -> u32 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.seen_epoch.fill(0);
            self.epoch = 1;
        }
        self.heap.clear();
        self.epoch
    }

    fn reconstruct(&self, end: usize) -> Vec<(&'a Edge, bool)> {
        let mut steps = Vec::with_capacity(MAX_HOPS);
        let mut curr = end;
        while let Some((parent, edge, reverse)) = self.prev[curr] {
            steps.push((edge, reverse));
            curr = parent;
        }
        steps.reverse();
        steps
    }

    fn generic_hub_hops(&self, nodes: &[usize]) -> u8 {
        if nodes.len() <= 2 {
            return 0;
        }
        nodes[1..nodes.len() - 1]
            .iter()
            .filter(|&&id| self.generic_hub[id])
            .count()
            .min(u8::MAX as usize) as u8
    }

    /// Bounded directed shortest path from `start` to `end` (up to `MAX_HOPS`),
    /// avoiding mega-hub intermediates, minimizing `(mega_hubs, inferred_count,
    /// file_hops, hops, intermediate_degree_sum)` so exact domain-level calls
    /// beat guessed links, generic file-import detours and utility hubs.
    fn directed_path(
        &mut self,
        index: &'a Index,
        start: usize,
        end: usize,
    ) -> Option<Vec<(&'a Edge, bool)>> {
        if start == end {
            return None;
        }
        let epoch = self.next_epoch();
        self.seen_epoch[start] = epoch;
        self.best_cost[start] = (0, 0, 0, 0, 0, 0);
        self.prev[start] = None;
        self.heap.push(Reverse(((0, 0, 0, 0, 0, 0), start)));

        while let Some(Reverse((cost @ (hub_hops, inferred, file_hops, _, hops, deg_sum), node))) =
            self.heap.pop()
        {
            if self.seen_epoch[node] == epoch && self.best_cost[node] < cost {
                continue;
            }
            if node == end {
                return Some(self.reconstruct(node));
            }
            if usize::from(hops) >= MAX_HOPS {
                continue;
            }
            self.edges_buf.clear();
            self.edges_buf
                .extend(index.outgoing(node).filter(|e| e.to != node));
            self.edges_buf.sort_by_key(|e| {
                let intermediate = e.to != end;
                (
                    intermediate && self.mega_hub[e.to],
                    intermediate && self.generic_hub[e.to],
                    e.inferred,
                    index.definitions[e.to].kind == "file",
                    kind_rank(e.kind),
                    &e.location,
                    e.to,
                )
            });
            for &edge in &self.edges_buf {
                let intermediate = edge.to != end;
                let is_mega = intermediate && self.mega_hub[edge.to];
                let is_file_hop = intermediate && index.definitions[edge.to].kind == "file";
                let deg_pen = if intermediate {
                    self.in_deg[edge.to].min(255) as u16
                } else {
                    0
                };
                let next_cost = (
                    hub_hops + u8::from(is_mega),
                    inferred + u8::from(edge.inferred),
                    file_hops + u8::from(is_file_hop),
                    0,
                    hops + 1,
                    deg_sum.saturating_add(deg_pen),
                );
                if self.seen_epoch[edge.to] != epoch || next_cost < self.best_cost[edge.to] {
                    self.seen_epoch[edge.to] = epoch;
                    self.best_cost[edge.to] = next_cost;
                    self.prev[edge.to] = Some((node, edge, false));
                    self.heap.push(Reverse((next_cost, edge.to)));
                }
            }
        }
        None
    }

    /// Bounded undirected fallback shortest path (up to `MAX_HOPS`), filtering
    /// out ultra-high-degree mega-hubs as intermediate bridges (`A -> MegaHub <- B`)
    /// while still permitting mega-hubs as explicit `start`/`end` endpoints,
    /// and minimizing `(generic_hubs, inferred_count, file_hops, reverse_count,
    /// hops, intermediate_degree_sum)`.
    fn undirected_path(
        &mut self,
        index: &'a Index,
        start: usize,
        end: usize,
    ) -> Option<Vec<(&'a Edge, bool)>> {
        if start == end {
            return None;
        }
        let epoch = self.next_epoch();
        self.seen_epoch[start] = epoch;
        self.best_cost[start] = (0, 0, 0, 0, 0, 0);
        self.prev[start] = None;
        self.heap.push(Reverse(((0, 0, 0, 0, 0, 0), start)));

        while let Some(Reverse((
            cost @ (hub_hops, inferred, file_hops, reverses, hops, deg_sum),
            node,
        ))) = self.heap.pop()
        {
            if self.seen_epoch[node] == epoch && self.best_cost[node] < cost {
                continue;
            }
            if node == end {
                return Some(self.reconstruct(node));
            }
            if usize::from(hops) >= MAX_HOPS {
                continue;
            }
            self.neighbors_buf.clear();
            self.neighbors_buf.extend(
                index
                    .outgoing(node)
                    .filter(|e| e.to != node)
                    .map(|e| (e.to, e, false))
                    .chain(index.incoming(node).filter_map(|e| {
                        let from = e.from?;
                        (from != node).then_some((from, e, true))
                    })),
            );
            self.neighbors_buf.sort_by_key(|&(target, e, rev)| {
                let intermediate = target != end;
                (
                    intermediate && self.generic_hub[target],
                    e.inferred,
                    index.definitions[target].kind == "file",
                    rev,
                    kind_rank(e.kind),
                    &e.location,
                    target,
                )
            });
            for &(target, edge, reverse) in &self.neighbors_buf {
                let intermediate = target != end;
                // Never bounce through ultra-high-degree infrastructure hubs as
                // intermediate bridges (e.g. `A -> Workspace <- B`).
                if intermediate && self.mega_hub[target] {
                    continue;
                }
                let is_generic = intermediate && self.generic_hub[target];
                let is_file_hop = intermediate && index.definitions[target].kind == "file";
                let deg_pen = if intermediate {
                    self.in_deg[target].min(255) as u16
                } else {
                    0
                };
                let next_cost = (
                    hub_hops + u8::from(is_generic),
                    inferred + u8::from(edge.inferred),
                    file_hops + u8::from(is_file_hop),
                    reverses + u8::from(reverse),
                    hops + 1,
                    deg_sum.saturating_add(deg_pen),
                );
                if self.seen_epoch[target] != epoch || next_cost < self.best_cost[target] {
                    self.seen_epoch[target] = epoch;
                    self.best_cost[target] = next_cost;
                    self.prev[target] = Some((node, edge, reverse));
                    self.heap.push(Reverse((next_cost, target)));
                }
            }
        }
        None
    }
}

fn build_graph_path(
    index: &Index,
    start_id: usize,
    raw_steps: Vec<(&Edge, bool)>,
    pair_score: f64,
    generic_hub_hops: u8,
) -> GraphPath {
    let mut nodes = Vec::with_capacity(raw_steps.len() + 1);
    nodes.push(start_id);
    let mut steps = Vec::with_capacity(raw_steps.len());
    let mut directed = true;
    let mut possible = false;
    let mut languages = BTreeSet::new();

    let start = NodeInfo::from_def(index, start_id);
    if let Some(lang) = start.language {
        languages.insert(lang);
    }
    let mut curr_node = start.clone();

    for (edge, reverse) in raw_steps {
        let next_id = if reverse {
            directed = false;
            edge.from.expect("reverse edge has source definition")
        } else {
            edge.to
        };
        possible |= edge.inferred;
        let to_node = NodeInfo::from_def(index, next_id);
        if let Some(lang) = to_node.language {
            languages.insert(lang);
        }
        let from_node = std::mem::replace(&mut curr_node, to_node.clone());
        steps.push(StepInfo {
            reverse,
            kind: edge_relationship(index, edge),
            possible: edge.inferred,
            at: edge.location.to_string(),
            from: from_node,
            to: to_node,
        });
        nodes.push(next_id);
    }

    let end = curr_node;
    GraphPath {
        start,
        end,
        hops: steps.len(),
        directed,
        possible,
        cross_language: languages.len() > 1,
        steps,
        nodes,
        pair_score,
        generic_hub_hops,
    }
}

fn is_contiguous_subsequence(needle: &[usize], haystack: &[usize]) -> bool {
    needle.len() < haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Expands Rust `trait` and concrete `struct`/`enum`/`union` seeds in `pool`
/// with their direct trait methods and trait-impl methods so relational and
/// `--graph` traces connect trait definitions, callers, and concrete
/// implementations even when per-file BM25 caps omit the method chunk.
fn expand_trait_pool(index: &Index, pool: &mut BTreeSet<usize>) {
    let initial: Vec<usize> = pool.iter().copied().collect();
    for id in initial {
        let def = &index.definitions[id];
        if !def.location.file.ends_with(".rs") || def.test {
            continue;
        }
        if def.kind == "trait" {
            for tm_id in rust_trait_methods(index, id) {
                pool.insert(tm_id);
                for edge in index.outgoing(tm_id) {
                    if is_trait_dispatch_edge(index, edge) && !index.definitions[edge.to].test {
                        pool.insert(edge.to);
                    }
                }
            }
        } else if parent_rust_trait(index, id).is_some() {
            for edge in index.outgoing(id) {
                if is_trait_dispatch_edge(index, edge) && !index.definitions[edge.to].test {
                    pool.insert(edge.to);
                }
            }
        } else if matches!(def.kind.as_str(), "struct" | "enum" | "union") {
            let prefix = format!("{}::", def.qualified);
            for cand in index.at(&justless_core::workspace::Location {
                file: def.location.file.clone(),
                start: 1,
                end: usize::MAX,
            }) {
                let cdef = &index.definitions[cand];
                if cdef.kind == "method"
                    && !cdef.test
                    && cdef
                        .qualified
                        .strip_prefix(&prefix)
                        .is_some_and(|rest| !rest.contains("::"))
                    && index
                        .incoming(cand)
                        .any(|edge| is_trait_dispatch_edge(index, edge))
                {
                    pool.insert(cand);
                }
            }
        }
    }
}

pub fn trace_in(index: &Index, question: &str, hits: &[Hit]) -> Vec<GraphPath> {
    let mut hit_ranks = BTreeMap::<usize, (usize, f64)>::new();
    for (rank, hit) in hits.iter().enumerate() {
        if let Some(id) = hit_definition(index, hit) {
            hit_ranks.entry(id).or_insert((rank, hit.score));
        }
    }

    let pairs: Vec<(usize, usize, f64)> =
        if let Some((left_clause, right_clause)) = split_relational_clauses(question) {
            let left_terms = text_terms(&left_clause);
            let right_terms = text_terms(&right_clause);
            let left_only: BTreeSet<&str> = left_terms
                .difference(&right_terms)
                .map(String::as_str)
                .collect();
            let right_only: BTreeSet<&str> = right_terms
                .difference(&left_terms)
                .map(String::as_str)
                .collect();
            let left_words = clause_words(&left_clause);
            let right_words = clause_words(&right_clause);

            let left_direct = direct_symbol_matches(index, &left_clause);
            let right_direct = direct_symbol_matches(index, &right_clause);
            let mut pool: BTreeSet<usize> = hit_ranks.keys().copied().collect();
            pool.extend(&left_direct);
            pool.extend(&right_direct);
            expand_trait_pool(index, &mut pool);

            let mut signals = DefSignals::default();
            let mut left_scored = Vec::new();
            let mut right_scored = Vec::new();
            let mut left_fallback = Vec::new();
            let mut right_fallback = Vec::new();
            for id in pool {
                let def = &index.definitions[id];
                let rank = hit_ranks.get(&id).map(|&(r, _)| r);
                signals.prepare(def);
                let mut l_score = signals.score(def, &left_terms, &left_only, &left_words, rank);
                let mut r_score = signals.score(def, &right_terms, &right_only, &right_words, rank);
                if left_direct.contains(&id) {
                    l_score += 12.0;
                }
                if right_direct.contains(&id) {
                    r_score += 12.0;
                }
                if l_score > 0.0 {
                    if l_score >= r_score {
                        left_scored.push((id, l_score));
                    }
                    if rank.is_some() {
                        left_fallback.push((id, l_score));
                    }
                }
                if r_score > 0.0 {
                    if r_score >= l_score {
                        right_scored.push((id, r_score));
                    }
                    if rank.is_some() {
                        right_fallback.push((id, r_score));
                    }
                }
            }
            // If one side got no exclusive owner (e.g. shared terms), allow its
            // positive-scoring matches as secondary candidates.
            if left_scored.is_empty() {
                left_scored = left_fallback;
            }
            if right_scored.is_empty() {
                right_scored = right_fallback;
            }

            let left_top = pick_diverse(index, left_scored, MAX_SIDE_CANDIDATES);
            let right_top = pick_diverse(index, right_scored, MAX_SIDE_CANDIDATES);
            let mut pairs = Vec::with_capacity(left_top.len() * right_top.len());
            for &(l_id, l_score) in &left_top {
                for &(r_id, r_score) in &right_top {
                    if l_id != r_id {
                        pairs.push((l_id, r_id, l_score + r_score));
                    }
                }
            }
            pairs
        } else {
            let mut pool: BTreeSet<usize> = hit_ranks.keys().copied().collect();
            pool.extend(direct_symbol_matches(index, question));
            expand_trait_pool(index, &mut pool);
            let scored: Vec<(usize, f64)> = pool
                .into_iter()
                .map(|id| {
                    let def = &index.definitions[id];
                    let mut s = hit_ranks
                        .get(&id)
                        .map_or(1.0, |&(rank, score)| score + 1.0 / (1.0 + rank as f64));
                    if def.kind == "file" {
                        s *= 0.25;
                    }
                    if def.test {
                        s *= 0.6;
                    }
                    (id, s)
                })
                .collect();
            let top = pick_diverse(index, scored, MAX_SIDE_CANDIDATES + 2);
            let mut pairs = Vec::with_capacity(top.len() * top.len().saturating_sub(1) / 2);
            for i in 0..top.len() {
                for j in (i + 1)..top.len() {
                    pairs.push((top[i].0, top[j].0, top[i].1 + top[j].1));
                }
            }
            pairs
        };

    // Prefer cross-file pairs first, falling back to same-file pairs if none connect.
    let mut found = Vec::<GraphPath>::new();
    let mut seen_routes = BTreeSet::<Vec<usize>>::new();
    let mut scratch = SearchScratch::new(index);

    for allow_same_file in [false, true] {
        if allow_same_file && !found.is_empty() {
            break;
        }
        for &(src, dst, pair_score) in &pairs {
            let same_file =
                index.definitions[src].location.file == index.definitions[dst].location.file;
            if same_file != allow_same_file {
                continue;
            }
            let make_path =
                |scratch: &SearchScratch<'_>, start_id: usize, steps: Vec<(&Edge, bool)>| {
                    let mut path = build_graph_path(index, start_id, steps, pair_score, 0);
                    path.generic_hub_hops = scratch.generic_hub_hops(&path.nodes);
                    path
                };
            let path = if let Some(steps) = scratch.directed_path(index, src, dst) {
                Some(make_path(&scratch, src, steps))
            } else if let Some(steps) = scratch.directed_path(index, dst, src) {
                Some(make_path(&scratch, dst, steps))
            } else {
                scratch
                    .undirected_path(index, src, dst)
                    .map(|steps| make_path(&scratch, src, steps))
            };
            if let Some(graph_path) = path
                && seen_routes.insert(graph_path.nodes.clone())
            {
                found.push(graph_path);
            }
        }
    }

    // Drop a path whose entire node chain is already a contiguous subpath of a
    // directed end-to-end chain (e.g. `list_orders -> purchase_orders` inside
    // `fetchOrders -> list_orders -> purchase_orders`).
    let directed_chains: Vec<Vec<usize>> = found
        .iter()
        .filter(|p| p.directed)
        .map(|p| p.nodes.clone())
        .collect();
    found.retain(|candidate| {
        !directed_chains
            .iter()
            .any(|chain| is_contiguous_subsequence(&candidate.nodes, chain))
    });

    // Rank: directed paths first, non-hub paths ahead of generic-hub bridges,
    // cross-file / cross-language connections ahead of same-file hops,
    // stronger endpoint match, exact edges, then fewer hops.
    found.sort_by(|a, b| {
        let a_same_file = a.start.file == a.end.file;
        let b_same_file = b.start.file == b.end.file;
        (!a.directed)
            .cmp(&(!b.directed))
            .then(a.generic_hub_hops.cmp(&b.generic_hub_hops))
            .then(a_same_file.cmp(&b_same_file))
            .then((!a.cross_language).cmp(&(!b.cross_language)))
            .then_with(|| b.pair_score.total_cmp(&a.pair_score))
            .then(a.hops.cmp(&b.hops))
            .then(a.possible.cmp(&b.possible))
            .then_with(|| a.start.file.cmp(&b.start.file))
            .then(a.start.start.cmp(&b.start.start))
            .then_with(|| a.end.file.cmp(&b.end.file))
            .then(a.end.start.cmp(&b.end.start))
    });
    found.truncate(MAX_PATHS);
    found
}

pub fn render_path(path: &GraphPath) -> String {
    let mut out = String::with_capacity(64 + path.steps.len() * 96);
    let show_lang = path.cross_language;
    let mode = if path.directed { "" } else { " · via reverse" };
    let _ = writeln!(
        out,
        "  {} ({}{mode})",
        path.start.label(show_lang),
        map::plural(path.hops, "hop"),
    );
    for step in &path.steps {
        let arrow = if step.reverse { "←" } else { "→" };
        let conf = if step.possible { "possible " } else { "" };
        let _ = writeln!(
            out,
            "    {arrow} {conf}{} at {} → {}",
            step.kind,
            step.at,
            step.to.label(show_lang),
        );
    }
    out
}

/// Minimum byte size needed to render the `Graph paths` header and its first
/// path (plus any `+N more` note when additional paths exist).
pub fn first_path_bytes(paths: &[GraphPath], explicit: bool) -> usize {
    if paths.is_empty() {
        return if explicit {
            "Graph paths · none within 5 hops\n".len()
        } else {
            0
        };
    }
    let header = format!("Graph paths · {}\n", paths.len());
    let first = render_path(&paths[0]);
    let more = if paths.len() > 1 {
        format!("  … +{} more\n", paths.len() - 1).len()
    } else {
        0
    };
    header.len() + first.len() + more
}

/// Renders the `Graph paths` section fitting whole paths within `max_bytes`.
pub fn render_section(paths: &[GraphPath], explicit: bool, max_bytes: usize) -> String {
    if paths.is_empty() {
        if !explicit {
            return String::new();
        }
        let empty = "Graph paths · none within 5 hops\n";
        return if empty.len() <= max_bytes {
            empty.to_owned()
        } else {
            String::new()
        };
    }
    let header = format!("Graph paths · {}\n", paths.len());
    if header.len() > max_bytes {
        return String::new();
    }
    let rendered: Vec<String> = paths.iter().map(render_path).collect();
    let full_len = header.len() + rendered.iter().map(String::len).sum::<usize>();
    if full_len <= max_bytes {
        return header + &rendered.concat();
    }
    let mut out = header;
    let mut shown = 0usize;
    for (idx, block) in rendered.iter().enumerate() {
        let remaining = rendered.len() - idx - 1;
        let more_len = if remaining > 0 {
            format!("  … +{remaining} more\n").len()
        } else {
            0
        };
        if out.len() + block.len() + more_len > max_bytes {
            break;
        }
        out.push_str(block);
        shown += 1;
    }
    if shown == 0 {
        return String::new();
    }
    if shown < rendered.len() {
        out.push_str(&format!("  … +{} more\n", rendered.len() - shown));
    }
    out
}

pub fn path_json(path: &GraphPath) -> Value {
    let steps: Vec<Value> = path
        .steps
        .iter()
        .map(|step| {
            json!({
                "direction": if step.reverse { "reverse" } else { "forward" },
                "kind": step.kind,
                "possible": step.possible,
                "at": step.at,
                "from": step.from.to_json(),
                "to": step.to.to_json(),
            })
        })
        .collect();
    json!({
        "from": path.start.to_json(),
        "to": path.end.to_json(),
        "hops": path.hops,
        "directed": path.directed,
        "possible": path.possible,
        "steps": steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relational_intent_detection_is_precise() {
        for relational in [
            "how does orders connect to purchase_orders?",
            "how do frontend orders connect to purchase_orders?",
            "connection between fetchOrders and purchase_orders",
            "path between frontend and sql",
            "path from checkout_total to apply_fee",
            "flow from api to database",
            "how does fetchOrders reach purchase_orders?",
            "trace orders to purchase_orders",
            "what links orders and purchase_orders?",
            "how does handler talk to storage?",
        ] {
            assert!(
                is_relational_question(relational),
                "expected relational intent for: {relational}"
            );
        }

        for ordinary in [
            "where are retries configured?",
            "how are retries configured?",
            "how does retry backoff work?",
            "connection reset",
            "upload retrying",
            "broken links in markdown",
            "RetryPolicy",
            "quorum notes",
        ] {
            assert!(
                !is_relational_question(ordinary),
                "unexpected relational trigger for: {ordinary}"
            );
        }
    }

    #[test]
    fn clause_splitting_extracts_both_concepts() {
        assert_eq!(
            split_relational_clauses("how do frontend orders connect to purchase_orders?"),
            Some(("frontend orders".into(), "purchase_orders".into()))
        );
        assert_eq!(
            split_relational_clauses("connection between fetchOrders and purchase_orders"),
            Some(("fetchOrders".into(), "purchase_orders".into()))
        );
        assert_eq!(
            split_relational_clauses("path from checkout_total to apply_fee"),
            Some(("checkout_total".into(), "apply_fee".into()))
        );
        assert_eq!(
            split_relational_clauses("how does fetchOrders reach purchase_orders?"),
            Some(("fetchOrders".into(), "purchase_orders".into()))
        );
    }

    #[test]
    fn graph_trace_and_ranking_preserve_directed_reverse_and_subpath_parity() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        };
        // Three-file directed chain `ingress -> dispatcher -> sink`, plus a sibling
        // leaf `audit_log` called by `dispatcher` so `sink` and `audit_log` connect
        // only via a reverse edge (`←`) through `dispatcher`.
        write(
            "src/ingress.py",
            "from src.dispatcher import dispatch_order\ndef handle_ingress(order):\n    return dispatch_order(order)\n",
        );
        write(
            "src/dispatcher.py",
            "from src.sink import persist_sink\nfrom src.audit import record_audit\ndef dispatch_order(order):\n    record_audit(order)\n    return persist_sink(order)\n",
        );
        write(
            "src/sink.py",
            "def persist_sink(order):\n    return order\n",
        );
        write(
            "src/audit.py",
            "def record_audit(order):\n    return order\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let ranking = crate::lookup::rank(
            &workspace,
            "how does handle_ingress connect to persist_sink?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        assert_eq!(ranking.hits[0].name, "handle_ingress");
        let index = Index::open(&workspace).unwrap();
        let directed = trace_in(
            &index,
            "how does handle_ingress connect to persist_sink?",
            &ranking.hits,
        );
        assert_eq!(directed.len(), 1, "{directed:?}");
        assert!(directed[0].directed);
        assert_eq!(directed[0].hops, 2);
        assert_eq!(directed[0].start.name, "handle_ingress");
        assert_eq!(directed[0].steps[0].to.name, "dispatch_order");
        assert_eq!(directed[0].end.name, "persist_sink");

        // Reusing dense epoch-stamped Dijkstra finds reverse-edge connections cleanly.
        let reverse_ranking = crate::lookup::rank(
            &workspace,
            "how does persist_sink connect to record_audit?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let reverse = trace_in(
            &index,
            "how does persist_sink connect to record_audit?",
            &reverse_ranking.hits,
        );
        assert_eq!(reverse.len(), 1, "{reverse:?}");
        assert!(!reverse[0].directed);
        assert_eq!(reverse[0].hops, 2);
        assert!(reverse[0].steps[0].reverse);
        assert_eq!(reverse[0].steps[0].to.name, "dispatch_order");
        assert!(!reverse[0].steps[1].reverse);
    }

    #[test]
    fn contains_ascii_case_insensitive_handles_uppercase_needles() {
        assert!(contains_ascii_case_insensitive(
            b"how does a connect to b",
            b"CONNECT"
        ));
        assert!(contains_ascii_case_insensitive(b"TRACE flow", b"trace"));
        assert!(!contains_ascii_case_insensitive(
            b"ordinary query",
            b"CONNECT"
        ));
    }

    #[test]
    fn mega_hubs_are_filtered_as_intermediate_bridges_but_allowed_as_endpoints() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        };

        write(
            "Cargo.toml",
            "[package]\nname = \"hubtest\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "pub mod workspace;\npub mod alpha;\npub mod beta;\npub mod gamma;\npub mod sticky;\npub mod callers;\n",
        );
        write("src/workspace.rs", "pub struct Workspace;\n");
        write("src/sticky.rs", "pub struct StickyCache;\n");
        write(
            "src/alpha.rs",
            concat!(
                "use crate::workspace::Workspace;\n",
                "use crate::sticky::StickyCache;\n",
                "pub struct AlphaShared {\n",
                "    pub ws: Workspace,\n",
                "    pub sticky: StickyCache,\n",
                "}\n",
            ),
        );
        // `beta` ONLY shares `Workspace` with `alpha` — zero domain link!
        write(
            "src/beta.rs",
            "use crate::workspace::Workspace;\npub fn beta_stats(_ws: &Workspace) {}\n",
        );
        // `gamma` shares BOTH `Workspace` (declared first!) and `StickyCache` with `alpha`.
        write(
            "src/gamma.rs",
            concat!(
                "use crate::workspace::Workspace;\n",
                "use crate::sticky::StickyCache;\n",
                "pub fn gamma_compact(_ws: &Workspace, _sticky: &StickyCache) {}\n",
            ),
        );
        // Give `Workspace` > 64 incoming references so it is an ultra-high-degree mega-hub.
        let mut callers = String::from("use crate::workspace::Workspace;\n");
        for i in 0..70 {
            callers.push_str(&format!("pub fn caller_{i}(_ws: &Workspace) {{}}\n"));
        }
        write("src/callers.rs", &callers);

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let index = Index::open(&workspace).unwrap();

        // 1. Unrelated symbols sharing ONLY mega-hub `Workspace` must NOT emit
        //    an `AlphaShared -> Workspace <- beta_stats` bridge path.
        let no_bridge_rank = crate::lookup::rank(
            &workspace,
            "how does AlphaShared connect to beta_stats?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let no_bridge = trace_in(
            &index,
            "how does AlphaShared connect to beta_stats?",
            &no_bridge_rank.hits,
        );
        assert!(
            no_bridge.is_empty(),
            "mega-hub Workspace should not act as intermediate bridge: {no_bridge:?}"
        );

        // 2. When a real domain bridge (`StickyCache`) exists alongside `Workspace`,
        //    BFS chooses `StickyCache` and never bounces through `Workspace`.
        let domain_rank = crate::lookup::rank(
            &workspace,
            "how does AlphaShared connect to gamma_compact?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let domain = trace_in(
            &index,
            "how does AlphaShared connect to gamma_compact?",
            &domain_rank.hits,
        );
        assert_eq!(domain.len(), 1, "{domain:?}");
        assert_eq!(domain[0].hops, 2, "{domain:?}");
        assert!(
            domain[0].steps[0].to.name.ends_with("StickyCache"),
            "expected domain bridge StickyCache, got: {domain:?}"
        );

        // 3. Explicit query targeting `Workspace` STILL finds direct 1-hop edges
        //    to `Workspace` as a seed/endpoint!
        let explicit_rank = crate::lookup::rank(
            &workspace,
            "how does AlphaShared connect to Workspace?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let explicit = trace_in(
            &index,
            "how does AlphaShared connect to Workspace?",
            &explicit_rank.hits,
        );
        assert!(!explicit.is_empty(), "explicit mega-hub endpoint must work");
        assert!(explicit[0].directed, "{explicit:?}");
        assert_eq!(explicit[0].hops, 1, "{explicit:?}");
        assert!(explicit[0].end.name.ends_with("Workspace"), "{explicit:?}");
    }

    #[test]
    fn generic_utility_type_loses_to_domain_bridge_in_small_repo() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"smallutil\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "pub mod err;\npub mod ticket;\npub mod sender;\npub mod receiver;\npub mod extra;\n",
        );
        write("src/err.rs", "pub struct Error;\n");
        write("src/ticket.rs", "pub struct Ticket;\n");
        write(
            "src/sender.rs",
            "use crate::err::Error;\nuse crate::ticket::Ticket;\npub fn send_job(_e: Error, _t: Ticket) {}\n",
        );
        write(
            "src/receiver.rs",
            "use crate::err::Error;\nuse crate::ticket::Ticket;\npub fn recv_job(_e: Error, _t: Ticket) {}\n",
        );
        write(
            "src/extra.rs",
            "use crate::err::Error;\npub fn a(_e: Error) {}\npub fn b(_e: Error) {}\npub fn c(_e: Error) {}\n",
        );

        let workspace = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root.clone(),
        };
        let index = Index::open(&workspace).unwrap();
        let ranking = crate::lookup::rank(
            &workspace,
            "how does send_job connect to recv_job?",
            &crate::lookup::Options {
                limit: 8,
                logs: false,
            },
        )
        .unwrap();
        let paths = trace_in(
            &index,
            "how does send_job connect to recv_job?",
            &ranking.hits,
        );
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(
            paths[0].steps[0].to.name.ends_with("Ticket"),
            "expected domain type Ticket over generic Error: {paths:?}"
        );
    }
}
