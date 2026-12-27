//! Zero-dependency code-graph fact extractors for IDL & API schema languages:
//! Protobuf (`.proto`), GraphQL (`.graphql`, `.gql`), Prisma (`.prisma`),
//! OpenAPI 3.x / Swagger 2.x, and AsyncAPI 2.x / 3.x (content-sniffed
//! `.yaml`, `.yml`, `.json`).
//!
//! Produces the same [`Definition`], [`Reference`], [`Import`], and [`Route`]
//! records as [`crate::polyglot`] without Tree-sitter or any external parser
//! crate, so IDL, OpenAPI, and AsyncAPI schemas stay indexed even under
//! `--no-default-features`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::polyglot::{Definition, Import, Reference, Route};
use crate::rust_syntax::{HttpMethod, Kind, join_route_paths, normalize_route_template};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize)]
pub enum IdlLanguage {
    Protobuf,
    GraphQl,
    Prisma,
    OpenApi,
    AsyncApi,
}

impl IdlLanguage {
    /// Detects an extension-unambiguous IDL schema language from a file path's
    /// extension. Content-sniffed formats such as OpenAPI/Swagger and AsyncAPI
    /// in `.yaml`/`.yml`/`.json` return `None` here; use [`Self::detect`] when
    /// source text is available.
    pub fn for_file(file: &str) -> Option<Self> {
        let ext = Path::new(file).extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("proto") {
            Some(Self::Protobuf)
        } else if ext.eq_ignore_ascii_case("graphql") || ext.eq_ignore_ascii_case("gql") {
            Some(Self::GraphQl)
        } else if ext.eq_ignore_ascii_case("prisma") {
            Some(Self::Prisma)
        } else {
            None
        }
    }

    /// Detects an IDL or API schema language from both path and source content,
    /// including content-sniffed OpenAPI 3.x / Swagger 2.x and AsyncAPI 2.x /
    /// 3.x specs in `.yaml`, `.yml`, and `.json` files.
    pub fn detect(file: &str, text: &str) -> Option<Self> {
        Self::for_file(file)
            .or_else(|| is_openapi_file(file, text).then_some(Self::OpenApi))
            .or_else(|| is_asyncapi_file(file, text).then_some(Self::AsyncApi))
    }

    /// Display name used in `map`, `lookup --graph`, `review`, and cross-area
    /// summaries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Protobuf => "Protobuf",
            Self::GraphQl => "GraphQL",
            Self::Prisma => "Prisma",
            Self::OpenApi => "OpenAPI",
            Self::AsyncApi => "AsyncAPI",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IdlFacts {
    pub language: IdlLanguage,
    pub lines: usize,
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
    pub imports: Vec<Import>,
    #[serde(default)]
    pub routes: Vec<Route>,
    /// Optional AsyncAPI 3.x channel addresses (`(def_idx, address)`) when a
    /// channel's broker address differs from its key name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channel_addresses: Vec<(usize, String)>,
}

/// Extract definitions, references, imports, and HTTP routes from an IDL,
/// OpenAPI/Swagger, or AsyncAPI schema file. Malformed or partial input
/// degrades gracefully and returns all valid facts parsed before/around the
/// malformed region.
pub fn parse(language: IdlLanguage, source: &str) -> IdlFacts {
    let lines = source.lines().count().max(1);
    let line_starts = compute_line_starts(source);
    let mut facts = IdlFacts {
        language,
        lines,
        definitions: Vec::new(),
        references: Vec::new(),
        imports: Vec::new(),
        routes: Vec::new(),
        channel_addresses: Vec::new(),
    };
    match language {
        IdlLanguage::Protobuf => parse_proto(source, &line_starts, &mut facts),
        IdlLanguage::GraphQl => parse_graphql(source, &line_starts, &mut facts),
        IdlLanguage::Prisma => parse_prisma(source, &line_starts, &mut facts),
        IdlLanguage::OpenApi => parse_openapi(source, &line_starts, &mut facts),
        IdlLanguage::AsyncApi => parse_asyncapi(source, &line_starts, &mut facts),
    }
    facts
}

// ---------------------------------------------------------------------------
// Shared line/token helpers
// ---------------------------------------------------------------------------

fn compute_line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

/// 1-based line number for a 0-based byte offset.
fn line_of(line_starts: &[usize], offset: usize) -> usize {
    line_starts.partition_point(|&start| start <= offset).max(1)
}

fn span_end_line(line_starts: &[usize], start: usize, end: usize) -> usize {
    line_of(line_starts, end.saturating_sub(1).max(start))
}

fn bom_len(source: &str) -> usize {
    if source.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TokKind {
    Ident,
    Str,
    Punct(u8),
    Spread,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

impl Tok {
    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }

    fn is_punct(&self, b: u8) -> bool {
        self.kind == TokKind::Punct(b)
    }

    fn is_ident(&self) -> bool {
        self.kind == TokKind::Ident
    }

    fn is_kw(&self, source: &str, kw: &str) -> bool {
        self.kind == TokKind::Ident && self.text(source) == kw
    }
}

fn unquote_string(raw: &str) -> String {
    let inner = if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Skips balanced delimiters starting at `tokens[pos]` (expected `open`),
/// leaving `pos` immediately past the matching `close` (or at EOF).
/// Returns the end byte of the closing token (or last token consumed).
fn skip_balanced(tokens: &[Tok], pos: &mut usize, open: u8, close: u8) -> usize {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(open) {
        return tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    }
    let mut depth = 0usize;
    let mut last_end = tokens[*pos].end;
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        last_end = tok.end;
        *pos += 1;
        if tok.is_punct(open) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
    }
    last_end
}

fn skip_quoted_bytes(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if b == quote {
            return i + 1;
        } else if b == b'\n' {
            // Unclosed single-line string; stop before newline so later lines recover.
            return i;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

// ---------------------------------------------------------------------------
// Protobuf (`.proto`)
// ---------------------------------------------------------------------------

fn is_proto_scalar(name: &str) -> bool {
    matches!(
        name,
        "double"
            | "float"
            | "int32"
            | "int64"
            | "uint32"
            | "uint64"
            | "sint32"
            | "sint64"
            | "fixed32"
            | "fixed64"
            | "sfixed32"
            | "sfixed64"
            | "bool"
            | "string"
            | "bytes"
    )
}

fn lex_proto(source: &str) -> Vec<Tok> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = bom_len(source);
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i += 2;
            if let Some(rel) = source[i..].find("*/") {
                i += rel + 2;
            } else {
                break;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = skip_quoted_bytes(bytes, i, b);
            tokens.push(Tok {
                kind: TokKind::Str,
                start,
                end: i,
            });
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        if matches!(
            b,
            b'{' | b'}'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b';'
                | b','
                | b'='
                | b'.'
                | b':'
        ) {
            tokens.push(Tok {
                kind: TokKind::Punct(b),
                start: i,
                end: i + 1,
            });
            i += 1;
            continue;
        }
        // Numbers or other punctuation.
        let start = i;
        if b.is_ascii() {
            i += 1;
            while i < bytes.len()
                && bytes[i].is_ascii()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(
                    bytes[i],
                    b'{' | b'}'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'<'
                        | b'>'
                        | b';'
                        | b','
                        | b'='
                        | b'.'
                        | b':'
                        | b'"'
                        | b'\''
                        | b'/'
                )
            {
                i += 1;
            }
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
        tokens.push(Tok {
            kind: TokKind::Other,
            start,
            end: i,
        });
    }
    tokens
}

fn parse_proto(source: &str, line_starts: &[usize], facts: &mut IdlFacts) {
    let tokens = lex_proto(source);
    let mut pos = 0usize;
    let mut scope = Vec::<String>::new();
    let mut package_name: Option<String> = None;
    parse_proto_items(
        source,
        line_starts,
        &tokens,
        &mut pos,
        &mut scope,
        &mut package_name,
        None,
        false,
        0,
        facts,
    );
    // Resolve same-file package-qualified message/enum references (e.g.
    // `acme.orders.v1.Order` or `.acme.orders.v1.Order.LineItem` inside a file
    // declaring `package acme.orders.v1;`) directly to their local definition
    // while keeping the source-written qualifier intact.
    if let Some(pkg) = package_name.as_deref() {
        let mut local_by_path = HashMap::<&str, Option<usize>>::new();
        for (id, def) in facts.definitions.iter().enumerate() {
            local_by_path
                .entry(def.path.as_str())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(id));
        }
        for r in &mut facts.references {
            if r.target.is_some() {
                continue;
            }
            let Some(qual) = r.qualifier.as_deref() else {
                continue;
            };
            if qual == pkg {
                if let Some(&Some(id)) = local_by_path.get(r.name.as_str()) {
                    r.target = Some(id);
                }
            } else if let Some(rest) = qual.strip_prefix(pkg).and_then(|s| s.strip_prefix('.')) {
                let nested = format!("{}::{}", rest.replace('.', "::"), r.name);
                if let Some(&Some(id)) = local_by_path.get(nested.as_str()) {
                    r.target = Some(id);
                }
            }
        }
    }
}

/// Parses a dotted Protobuf type reference (`[.] ident ( . ident )*`), returning
/// `Some((short_name, qualifier, line))` when it refers to a non-scalar type.
fn parse_proto_type_ref(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
) -> Option<(String, Option<String>, usize)> {
    let save = *pos;
    if *pos < tokens.len() && tokens[*pos].is_punct(b'.') {
        *pos += 1;
    }
    if *pos >= tokens.len() || !tokens[*pos].is_ident() {
        *pos = save;
        return None;
    }
    let mut segments = Vec::new();
    let mut last_tok = tokens[*pos];
    segments.push(last_tok.text(source));
    *pos += 1;
    while *pos + 1 < tokens.len() && tokens[*pos].is_punct(b'.') && tokens[*pos + 1].is_ident() {
        *pos += 1;
        last_tok = tokens[*pos];
        segments.push(last_tok.text(source));
        *pos += 1;
    }
    let line = line_of(line_starts, last_tok.start);
    if segments.len() == 1 {
        let name = segments[0];
        if is_proto_scalar(name) {
            return None;
        }
        Some((name.to_owned(), None, line))
    } else {
        let last = segments.pop().expect("non-empty segments");
        let qual = segments.join(".");
        Some((last.to_owned(), Some(qual), line))
    }
}

/// Advances past the remainder of a Protobuf statement up to (and consuming) `;`,
/// skipping any balanced `{...}`, `[...]`, or `(...)` along the way. Stops
/// before an unmatched `}`.
fn skip_proto_stmt_tail(tokens: &[Tok], pos: &mut usize) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b';') {
            last_end = tok.end;
            *pos += 1;
            break;
        }
        if tok.is_punct(b'}') {
            break;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
            continue;
        }
        if tok.is_punct(b'[') {
            last_end = skip_balanced(tokens, pos, b'[', b']');
            continue;
        }
        if tok.is_punct(b'(') {
            last_end = skip_balanced(tokens, pos, b'(', b')');
            continue;
        }
        last_end = tok.end;
        *pos += 1;
    }
    last_end
}

const MAX_PROTO_DEPTH: usize = 64;

#[allow(clippy::too_many_arguments)]
fn parse_proto_items(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    scope: &mut Vec<String>,
    package_name: &mut Option<String>,
    owner: Option<usize>,
    in_block: bool,
    depth: usize,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);

    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            if in_block {
                return last_end;
            }
            continue;
        }
        if tok.is_punct(b';') {
            last_end = tok.end;
            *pos += 1;
            continue;
        }

        // Top-level `import [public|weak] "path.proto";`
        if !in_block && tok.is_kw(source, "import") {
            let line = line_of(line_starts, tok.start);
            *pos += 1;
            let mut reexport = false;
            if *pos < tokens.len()
                && (tokens[*pos].is_kw(source, "public") || tokens[*pos].is_kw(source, "weak"))
            {
                reexport = tokens[*pos].is_kw(source, "public");
                *pos += 1;
            }
            if *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
                let path = unquote_string(tokens[*pos].text(source));
                *pos += 1;
                if !path.is_empty() {
                    facts.imports.push(Import {
                        path,
                        line,
                        bindings: BTreeMap::new(),
                        reexport,
                        wildcard: true,
                        namespace: None,
                    });
                }
            }
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }

        // Top-level `package acme.orders.v1;`
        if !in_block && tok.is_kw(source, "package") {
            *pos += 1;
            if package_name.is_none() && *pos < tokens.len() && tokens[*pos].is_ident() {
                let mut segs = vec![tokens[*pos].text(source)];
                *pos += 1;
                while *pos + 1 < tokens.len()
                    && tokens[*pos].is_punct(b'.')
                    && tokens[*pos + 1].is_ident()
                {
                    *pos += 1;
                    segs.push(tokens[*pos].text(source));
                    *pos += 1;
                }
                *package_name = Some(segs.join("."));
            }
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }

        // Non-symbol metadata directives: `syntax`, `edition`, `package`, `option`, `reserved`, `extensions`
        if tok.is_kw(source, "syntax")
            || tok.is_kw(source, "edition")
            || tok.is_kw(source, "package")
            || tok.is_kw(source, "option")
            || tok.is_kw(source, "reserved")
            || tok.is_kw(source, "extensions")
        {
            *pos += 1;
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }

        // `service FooService { ... }`
        if !in_block && tok.is_kw(source, "service") {
            let start_byte = tok.start;
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                let name_tok = tokens[*pos];
                let svc_name = name_tok.text(source).to_owned();
                *pos += 1;
                let header_end = name_tok.end;
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: svc_name.clone(),
                    kind: "service".to_owned(),
                    path: svc_name.clone(),
                    start: line_of(line_starts, start_byte),
                    end: line_of(line_starts, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                    *pos += 1;
                    let end_byte = parse_proto_service_body(
                        source,
                        line_starts,
                        tokens,
                        pos,
                        &svc_name,
                        facts,
                    );
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                    last_end = end_byte;
                }
            } else {
                last_end = skip_proto_stmt_tail(tokens, pos);
            }
            continue;
        }

        // `message Foo { ... }`
        if tok.is_kw(source, "message") {
            let start_byte = tok.start;
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                let name_tok = tokens[*pos];
                let msg_name = name_tok.text(source).to_owned();
                *pos += 1;
                let header_end = name_tok.end;
                let path = qualified_scope(scope, &msg_name);
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: msg_name.clone(),
                    kind: "message".to_owned(),
                    path,
                    start: line_of(line_starts, start_byte),
                    end: line_of(line_starts, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                    let end_byte = if depth >= MAX_PROTO_DEPTH {
                        skip_balanced(tokens, pos, b'{', b'}')
                    } else {
                        *pos += 1;
                        scope.push(msg_name);
                        let end_byte = parse_proto_items(
                            source,
                            line_starts,
                            tokens,
                            pos,
                            scope,
                            package_name,
                            Some(def_id),
                            true,
                            depth + 1,
                            facts,
                        );
                        scope.pop();
                        end_byte
                    };
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                    last_end = end_byte;
                }
            } else {
                last_end = skip_proto_stmt_tail(tokens, pos);
            }
            continue;
        }

        // `enum Status { ... }`
        if tok.is_kw(source, "enum") {
            let start_byte = tok.start;
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                let name_tok = tokens[*pos];
                let enum_name = name_tok.text(source).to_owned();
                *pos += 1;
                let header_end = name_tok.end;
                let path = qualified_scope(scope, &enum_name);
                let end_byte = if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                    skip_balanced(tokens, pos, b'{', b'}')
                } else {
                    header_end
                };
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end,
                    name: enum_name,
                    kind: "enum".to_owned(),
                    path,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                last_end = end_byte;
            } else {
                last_end = skip_proto_stmt_tail(tokens, pos);
            }
            continue;
        }

        // `oneof payment { ... }` — fields attach to the enclosing `message` owner.
        if in_block && tok.is_kw(source, "oneof") {
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                *pos += 1;
            }
            if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                if depth >= MAX_PROTO_DEPTH {
                    last_end = skip_balanced(tokens, pos, b'{', b'}');
                } else {
                    *pos += 1;
                    last_end = parse_proto_items(
                        source,
                        line_starts,
                        tokens,
                        pos,
                        scope,
                        package_name,
                        owner,
                        true,
                        depth + 1,
                        facts,
                    );
                }
            } else {
                last_end = skip_proto_stmt_tail(tokens, pos);
            }
            continue;
        }

        // `extend Target { ... }`
        if tok.is_kw(source, "extend") {
            *pos += 1;
            if let Some((name, qualifier, line)) =
                parse_proto_type_ref(source, line_starts, tokens, pos)
            {
                facts.references.push(Reference {
                    name,
                    from: owner,
                    line,
                    kind: Kind::Reference,
                    qualifier,
                    target: None,
                });
            }
            if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                if depth >= MAX_PROTO_DEPTH {
                    last_end = skip_balanced(tokens, pos, b'{', b'}');
                } else {
                    *pos += 1;
                    last_end = parse_proto_items(
                        source,
                        line_starts,
                        tokens,
                        pos,
                        scope,
                        package_name,
                        owner,
                        true,
                        depth + 1,
                        facts,
                    );
                }
            } else {
                last_end = skip_proto_stmt_tail(tokens, pos);
            }
            continue;
        }

        // Message/oneof/extend fields (only inside blocks)
        if in_block {
            // `map<KeyType, ValueType> field_name = N;`
            if tok.is_kw(source, "map") && tokens.get(*pos + 1).is_some_and(|t| t.is_punct(b'<')) {
                *pos += 2; // consume `map` and `<`
                if let Some((key_name, key_qual, key_line)) =
                    parse_proto_type_ref(source, line_starts, tokens, pos)
                {
                    facts.references.push(Reference {
                        name: key_name,
                        from: owner,
                        line: key_line,
                        kind: Kind::Reference,
                        qualifier: key_qual,
                        target: None,
                    });
                }
                while *pos < tokens.len()
                    && !tokens[*pos].is_punct(b',')
                    && !tokens[*pos].is_punct(b'>')
                    && !tokens[*pos].is_punct(b';')
                    && !tokens[*pos].is_punct(b'}')
                {
                    *pos += 1;
                }
                if *pos < tokens.len() && tokens[*pos].is_punct(b',') {
                    *pos += 1;
                    if let Some((val_name, val_qual, val_line)) =
                        parse_proto_type_ref(source, line_starts, tokens, pos)
                    {
                        facts.references.push(Reference {
                            name: val_name,
                            from: owner,
                            line: val_line,
                            kind: Kind::Reference,
                            qualifier: val_qual,
                            target: None,
                        });
                    }
                }
                while *pos < tokens.len()
                    && !tokens[*pos].is_punct(b'>')
                    && !tokens[*pos].is_punct(b';')
                    && !tokens[*pos].is_punct(b'}')
                {
                    *pos += 1;
                }
                if *pos < tokens.len() && tokens[*pos].is_punct(b'>') {
                    *pos += 1;
                }
                last_end = skip_proto_stmt_tail(tokens, pos);
                continue;
            }

            // Optional label: `optional | required | repeated`
            let field_start = tok.start;
            if tok.is_kw(source, "optional")
                || tok.is_kw(source, "required")
                || tok.is_kw(source, "repeated")
            {
                *pos += 1;
            }

            // Proto2 `group GroupName = N { ... }`
            if *pos < tokens.len() && tokens[*pos].is_kw(source, "group") {
                *pos += 1;
                if *pos < tokens.len() && tokens[*pos].is_ident() {
                    let name_tok = tokens[*pos];
                    let group_name = name_tok.text(source).to_owned();
                    *pos += 1;
                    // Skip `= N` up to `{`
                    while *pos < tokens.len()
                        && !tokens[*pos].is_punct(b'{')
                        && !tokens[*pos].is_punct(b';')
                        && !tokens[*pos].is_punct(b'}')
                    {
                        *pos += 1;
                    }
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                        let header_end = tokens[*pos].start;
                        let path = qualified_scope(scope, &group_name);
                        let def_id = facts.definitions.len();
                        facts.definitions.push(Definition {
                            bytes: field_start..header_end,
                            signature_start: field_start,
                            header_end,
                            name: group_name.clone(),
                            kind: "message".to_owned(),
                            path,
                            start: line_of(line_starts, field_start),
                            end: line_of(line_starts, header_end),
                            declaration: line_of(line_starts, name_tok.start),
                            test: false,
                        });
                        let end_byte = if depth >= MAX_PROTO_DEPTH {
                            skip_balanced(tokens, pos, b'{', b'}')
                        } else {
                            *pos += 1;
                            scope.push(group_name);
                            let end_byte = parse_proto_items(
                                source,
                                line_starts,
                                tokens,
                                pos,
                                scope,
                                package_name,
                                Some(def_id),
                                true,
                                depth + 1,
                                facts,
                            );
                            scope.pop();
                            end_byte
                        };
                        facts.definitions[def_id].bytes = field_start..end_byte;
                        facts.definitions[def_id].end =
                            span_end_line(line_starts, field_start, end_byte);
                        last_end = end_byte;
                    }
                } else {
                    last_end = skip_proto_stmt_tail(tokens, pos);
                }
                continue;
            }

            // Regular field: `<TypeRef> <field_name> = <number> [options];`
            let before = *pos;
            if let Some((type_name, type_qual, type_line)) =
                parse_proto_type_ref(source, line_starts, tokens, pos)
            {
                // Verify a field name identifier follows (avoids misparsing stray tokens).
                if *pos < tokens.len() && tokens[*pos].is_ident() {
                    facts.references.push(Reference {
                        name: type_name,
                        from: owner,
                        line: type_line,
                        kind: Kind::Reference,
                        qualifier: type_qual,
                        target: None,
                    });
                }
                last_end = skip_proto_stmt_tail(tokens, pos);
                continue;
            }
            // Scalar field or unrecognized statement: make sure we advance.
            if *pos == before {
                *pos += 1;
            }
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }

        // Unrecognized top-level token: skip block or advance safely.
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }

    last_end
}

fn parse_proto_service_body(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    svc_name: &str,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);

    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        if tok.is_punct(b';') {
            last_end = tok.end;
            *pos += 1;
            continue;
        }
        if tok.is_kw(source, "option") {
            *pos += 1;
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }
        if tok.is_kw(source, "rpc") {
            let start_byte = tok.start;
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                let name_tok = tokens[*pos];
                let rpc_name = name_tok.text(source).to_owned();
                *pos += 1;
                let mut refs = Vec::new();
                // Request: `([stream] ReqType)`
                if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
                    *pos += 1;
                    if *pos + 1 < tokens.len()
                        && tokens[*pos].is_kw(source, "stream")
                        && (tokens[*pos + 1].is_ident() || tokens[*pos + 1].is_punct(b'.'))
                    {
                        *pos += 1;
                    }
                    if let Some(r) = parse_proto_type_ref(source, line_starts, tokens, pos) {
                        refs.push(r);
                    }
                    while *pos < tokens.len()
                        && !tokens[*pos].is_punct(b')')
                        && !tokens[*pos].is_punct(b';')
                        && !tokens[*pos].is_punct(b'}')
                    {
                        *pos += 1;
                    }
                    if *pos < tokens.len() && tokens[*pos].is_punct(b')') {
                        *pos += 1;
                    }
                }
                // `returns ([stream] RespType)`
                let mut header_end = tokens
                    .get(pos.saturating_sub(1))
                    .map_or(name_tok.end, |t| t.end);
                if *pos < tokens.len() && tokens[*pos].is_kw(source, "returns") {
                    *pos += 1;
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
                        *pos += 1;
                        if *pos + 1 < tokens.len()
                            && tokens[*pos].is_kw(source, "stream")
                            && (tokens[*pos + 1].is_ident() || tokens[*pos + 1].is_punct(b'.'))
                        {
                            *pos += 1;
                        }
                        if let Some(r) = parse_proto_type_ref(source, line_starts, tokens, pos) {
                            refs.push(r);
                        }
                        while *pos < tokens.len()
                            && !tokens[*pos].is_punct(b')')
                            && !tokens[*pos].is_punct(b';')
                            && !tokens[*pos].is_punct(b'}')
                        {
                            *pos += 1;
                        }
                        if *pos < tokens.len() && tokens[*pos].is_punct(b')') {
                            header_end = tokens[*pos].end;
                            *pos += 1;
                        }
                    }
                }
                let mut rpc_routes = Vec::new();
                let end_byte = if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                    let close_end = parse_proto_rpc_body(source, tokens, pos, &mut rpc_routes);
                    if *pos < tokens.len() && tokens[*pos].is_punct(b';') {
                        let semi_end = tokens[*pos].end;
                        *pos += 1;
                        semi_end
                    } else {
                        close_end
                    }
                } else if *pos < tokens.len() && tokens[*pos].is_punct(b';') {
                    let semi_end = tokens[*pos].end;
                    *pos += 1;
                    semi_end
                } else {
                    header_end
                };
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end,
                    name: rpc_name.clone(),
                    kind: "rpc".to_owned(),
                    path: format!("{svc_name}::{rpc_name}"),
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                for (name, qualifier, line) in refs {
                    facts.references.push(Reference {
                        name,
                        from: Some(def_id),
                        line,
                        kind: Kind::Reference,
                        qualifier,
                        target: None,
                    });
                }
                let mut seen_rpc_routes = HashSet::<(HttpMethod, String)>::new();
                for (method, path) in rpc_routes {
                    if seen_rpc_routes.insert((method, path.clone())) {
                        facts.routes.push(Route {
                            method: Some(method),
                            path,
                            handler: def_id,
                        });
                    }
                }
                last_end = end_byte;
                continue;
            }
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }

    last_end
}

/// Normalizes a gRPC-Gateway / Google API HTTP path template such as
/// `"/v1/orders/{id}"`, `"/v1/{name=projects/*/orders/*}"`, or
/// `"/v1/orders/{id}:cancel"` into the canonical route template format shared
/// with OpenAPI and polyglot HTTP routers.
fn normalize_proto_http_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut expanded = String::with_capacity(trimmed.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                return None;
            }
            let inner = trimmed[start..i - 1].trim();
            if inner.is_empty() {
                return None;
            }
            if let Some((_, pat)) = inner.split_once('=') {
                let pat = pat.trim();
                if pat.contains('/') {
                    let mut first = true;
                    for seg in pat.split('/') {
                        if seg.is_empty() {
                            continue;
                        }
                        if !first {
                            expanded.push('/');
                        }
                        first = false;
                        if seg == "*" || seg == "**" {
                            expanded.push_str(":param");
                        } else {
                            expanded.push_str(seg);
                        }
                    }
                } else {
                    expanded.push_str(":param");
                }
            } else {
                expanded.push_str(":param");
            }
        } else {
            let ch = trimmed[i..].chars().next()?;
            expanded.push(ch);
            i += ch.len_utf8();
        }
    }
    normalize_route_template(&expanded)
}

/// Reads one or more adjacent Protobuf string literals (which Protobuf
/// concatenates at parse time) starting at `tokens[*pos]`.
fn parse_proto_concat_string(source: &str, tokens: &[Tok], pos: &mut usize) -> Option<String> {
    if *pos >= tokens.len() || tokens[*pos].kind != TokKind::Str {
        return None;
    }
    let mut out = String::new();
    while *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
        out.push_str(&unquote_string(tokens[*pos].text(source)));
        *pos += 1;
    }
    Some(out)
}

/// Consumes `(google.api.http)` or `(.google.api.http)` if present at
/// `tokens[*pos]`, advancing past the closing `)`.
fn consume_google_api_http_opt_name(source: &str, tokens: &[Tok], pos: &mut usize) -> bool {
    let save = *pos;
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'(') {
        return false;
    }
    *pos += 1;
    if *pos < tokens.len() && tokens[*pos].is_punct(b'.') {
        *pos += 1;
    }
    let expected = ["google", "api", "http"];
    for (idx, seg) in expected.iter().enumerate() {
        if idx > 0 {
            if *pos >= tokens.len() || !tokens[*pos].is_punct(b'.') {
                *pos = save;
                return false;
            }
            *pos += 1;
        }
        if *pos >= tokens.len() || !tokens[*pos].is_kw(source, seg) {
            *pos = save;
            return false;
        }
        *pos += 1;
    }
    if *pos < tokens.len() && tokens[*pos].is_punct(b')') {
        *pos += 1;
        true
    } else {
        *pos = save;
        false
    }
}

/// Parses a Protobuf `google.api.HttpRule` textformat block `{ ... }`,
/// extracting `get`/`post`/`put`/`patch`/`delete`, `custom { kind, path }`,
/// and nested `additional_bindings`.
fn parse_proto_http_rule_block(
    source: &str,
    tokens: &[Tok],
    pos: &mut usize,
    out: &mut Vec<(HttpMethod, String)>,
    depth: u8,
) {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'{') {
        return;
    }
    if depth >= 8 {
        skip_balanced(tokens, pos, b'{', b'}');
        return;
    }
    *pos += 1; // consume `{`
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            *pos += 1;
            return;
        }
        if tok.is_punct(b';') || tok.is_punct(b',') {
            *pos += 1;
            continue;
        }
        if tok.is_ident() {
            let key = tok.text(source);
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                *pos += 1;
            }
            match key {
                "get" | "post" | "put" | "patch" | "delete" => {
                    if let Some(raw) = parse_proto_concat_string(source, tokens, pos)
                        && let Some(method) = HttpMethod::parse(key)
                        && let Some(path) = normalize_proto_http_path(&raw)
                    {
                        out.push((method, path));
                    }
                }
                "custom" => {
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                        *pos += 1;
                        let mut custom_kind: Option<HttpMethod> = None;
                        let mut custom_path: Option<String> = None;
                        while *pos < tokens.len() && !tokens[*pos].is_punct(b'}') {
                            let ctok = tokens[*pos];
                            if ctok.is_ident() {
                                let ck = ctok.text(source);
                                *pos += 1;
                                if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                                    *pos += 1;
                                }
                                if ck == "kind" {
                                    if let Some(raw) =
                                        parse_proto_concat_string(source, tokens, pos)
                                    {
                                        custom_kind = HttpMethod::parse(&raw);
                                    }
                                } else if ck == "path" {
                                    if let Some(raw) =
                                        parse_proto_concat_string(source, tokens, pos)
                                    {
                                        custom_path = normalize_proto_http_path(&raw);
                                    }
                                } else if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                                    skip_balanced(tokens, pos, b'{', b'}');
                                } else if *pos < tokens.len() && tokens[*pos].is_punct(b'[') {
                                    skip_balanced(tokens, pos, b'[', b']');
                                } else if *pos < tokens.len() && !tokens[*pos].is_punct(b'}') {
                                    *pos += 1;
                                }
                            } else if ctok.is_punct(b'{') {
                                skip_balanced(tokens, pos, b'{', b'}');
                            } else if ctok.is_punct(b'[') {
                                skip_balanced(tokens, pos, b'[', b']');
                            } else {
                                *pos += 1;
                            }
                        }
                        if *pos < tokens.len() && tokens[*pos].is_punct(b'}') {
                            *pos += 1;
                        }
                        if let (Some(method), Some(path)) = (custom_kind, custom_path) {
                            out.push((method, path));
                        }
                    }
                }
                "additional_bindings" => {
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                        parse_proto_http_rule_block(source, tokens, pos, out, depth + 1);
                    } else if *pos < tokens.len() && tokens[*pos].is_punct(b'[') {
                        *pos += 1;
                        while *pos < tokens.len() && !tokens[*pos].is_punct(b']') {
                            if tokens[*pos].is_punct(b'{') {
                                parse_proto_http_rule_block(source, tokens, pos, out, depth + 1);
                            } else {
                                *pos += 1;
                            }
                        }
                        if *pos < tokens.len() && tokens[*pos].is_punct(b']') {
                            *pos += 1;
                        }
                    }
                }
                _ => {
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                        skip_balanced(tokens, pos, b'{', b'}');
                    } else if *pos < tokens.len() && tokens[*pos].is_punct(b'[') {
                        skip_balanced(tokens, pos, b'[', b']');
                    } else if *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
                        let _ = parse_proto_concat_string(source, tokens, pos);
                    } else if *pos < tokens.len() && !tokens[*pos].is_punct(b'}') {
                        *pos += 1;
                    }
                }
            }
            continue;
        }
        if tok.is_punct(b'{') {
            skip_balanced(tokens, pos, b'{', b'}');
        } else if tok.is_punct(b'[') {
            skip_balanced(tokens, pos, b'[', b']');
        } else {
            *pos += 1;
        }
    }
}

/// Parses an `rpc ... { ... }` options block, returning its end byte offset
/// and extracting any `option (google.api.http)` HTTP route bindings.
fn parse_proto_rpc_body(
    source: &str,
    tokens: &[Tok],
    pos: &mut usize,
    out: &mut Vec<(HttpMethod, String)>,
) -> usize {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'{') {
        return tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    }
    let mut last_end = tokens[*pos].end;
    *pos += 1; // consume `{`
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        if tok.is_punct(b';') {
            last_end = tok.end;
            *pos += 1;
            continue;
        }
        if tok.is_kw(source, "option") {
            *pos += 1;
            if consume_google_api_http_opt_name(source, tokens, pos) {
                // Sub-field form: `option (google.api.http).get = "/v1/orders/{id}";`
                if *pos + 1 < tokens.len()
                    && tokens[*pos].is_punct(b'.')
                    && tokens[*pos + 1].is_ident()
                {
                    let sub_key = tokens[*pos + 1].text(source);
                    *pos += 2;
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'=') {
                        *pos += 1;
                        if matches!(sub_key, "get" | "post" | "put" | "patch" | "delete")
                            && let Some(raw) = parse_proto_concat_string(source, tokens, pos)
                            && let Some(method) = HttpMethod::parse(sub_key)
                            && let Some(path) = normalize_proto_http_path(&raw)
                        {
                            out.push((method, path));
                        }
                    }
                } else if *pos < tokens.len() && tokens[*pos].is_punct(b'=') {
                    *pos += 1;
                    if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                        parse_proto_http_rule_block(source, tokens, pos, out, 0);
                    }
                }
            }
            last_end = skip_proto_stmt_tail(tokens, pos);
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }
    last_end
}

fn qualified_scope(scope: &[String], name: &str) -> String {
    if scope.is_empty() {
        name.to_owned()
    } else {
        format!("{}::{name}", scope.join("::"))
    }
}

// ---------------------------------------------------------------------------
// GraphQL (`.graphql`, `.gql`)
// ---------------------------------------------------------------------------

fn is_graphql_scalar(name: &str) -> bool {
    matches!(name, "ID" | "String" | "Int" | "Float" | "Boolean")
}

fn is_graphql_top_keyword(word: &str) -> bool {
    matches!(
        word,
        "type"
            | "input"
            | "interface"
            | "enum"
            | "union"
            | "scalar"
            | "schema"
            | "directive"
            | "extend"
            | "query"
            | "mutation"
            | "subscription"
            | "fragment"
    )
}

fn lex_graphql(source: &str) -> Vec<Tok> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = bom_len(source);
    while i < bytes.len() {
        let b = bytes[i];
        // Commas are insignificant whitespace in GraphQL.
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block string `"""..."""`
        if bytes[i..].starts_with(b"\"\"\"") {
            let start = i;
            i += 3;
            let mut closed = false;
            while i + 3 <= bytes.len() {
                if bytes[i] == b'\\' && bytes[i + 1..].starts_with(b"\"\"\"") {
                    i += 4;
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    i += 3;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
            tokens.push(Tok {
                kind: TokKind::Str,
                start,
                end: i,
            });
            continue;
        }
        if b == b'"' {
            let start = i;
            i = skip_quoted_bytes(bytes, i, b'"');
            tokens.push(Tok {
                kind: TokKind::Str,
                start,
                end: i,
            });
            continue;
        }
        if bytes[i..].starts_with(b"...") {
            tokens.push(Tok {
                kind: TokKind::Spread,
                start: i,
                end: i + 3,
            });
            i += 3;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        if matches!(
            b,
            b'{' | b'}'
                | b'('
                | b')'
                | b'['
                | b']'
                | b':'
                | b'='
                | b'|'
                | b'&'
                | b'!'
                | b'@'
                | b'$'
        ) {
            tokens.push(Tok {
                kind: TokKind::Punct(b),
                start: i,
                end: i + 1,
            });
            i += 1;
            continue;
        }
        let start = i;
        if b.is_ascii() {
            i += 1;
            while i < bytes.len()
                && bytes[i].is_ascii()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(
                    bytes[i],
                    b',' | b'#'
                        | b'"'
                        | b'{'
                        | b'}'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b':'
                        | b'='
                        | b'|'
                        | b'&'
                        | b'!'
                        | b'@'
                        | b'$'
                )
            {
                i += 1;
            }
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
        tokens.push(Tok {
            kind: TokKind::Other,
            start,
            end: i,
        });
    }
    tokens
}

/// Pre-scans `schema { query: X mutation: Y subscription: Z }` declarations so
/// custom root operation type names are recognized even when `schema` appears
/// after the `type` definitions.
fn discover_graphql_roots<'a>(source: &'a str, tokens: &[Tok]) -> HashMap<&'a str, &'static str> {
    let mut roots = HashMap::from([
        ("Query", "query"),
        ("Mutation", "mutation"),
        ("Subscription", "subscription"),
    ]);
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].is_punct(b'{') {
            skip_balanced(tokens, &mut i, b'{', b'}');
            continue;
        }
        if tokens[i].is_kw(source, "schema") {
            i += 1;
            skip_graphql_directives(tokens, &mut i);
            if i < tokens.len() && tokens[i].is_punct(b'{') {
                i += 1;
                while i < tokens.len() && !tokens[i].is_punct(b'}') {
                    if tokens[i].is_ident()
                        && tokens.get(i + 1).is_some_and(|t| t.is_punct(b':'))
                        && tokens.get(i + 2).is_some_and(Tok::is_ident)
                    {
                        let op = tokens[i].text(source);
                        let target = tokens[i + 2].text(source);
                        match op {
                            "query" => {
                                roots.insert(target, "query");
                            }
                            "mutation" => {
                                roots.insert(target, "mutation");
                            }
                            "subscription" => {
                                roots.insert(target, "subscription");
                            }
                            _ => {}
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                if i < tokens.len() && tokens[i].is_punct(b'}') {
                    i += 1;
                }
            }
            continue;
        }
        i += 1;
    }
    roots
}

fn skip_graphql_directives(tokens: &[Tok], pos: &mut usize) -> Option<usize> {
    let mut last_end = None;
    while *pos < tokens.len() && tokens[*pos].is_punct(b'@') {
        last_end = Some(tokens[*pos].end);
        *pos += 1;
        if *pos < tokens.len() && tokens[*pos].is_ident() {
            last_end = Some(tokens[*pos].end);
            *pos += 1;
        }
        if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
            last_end = Some(skip_balanced(tokens, pos, b'(', b')'));
        }
    }
    last_end
}

fn skip_graphql_value(tokens: &[Tok], pos: &mut usize) -> Option<usize> {
    let tok = *tokens.get(*pos)?;
    if tok.is_punct(b'{') {
        Some(skip_balanced(tokens, pos, b'{', b'}'))
    } else if tok.is_punct(b'[') {
        Some(skip_balanced(tokens, pos, b'[', b']'))
    } else if tok.is_punct(b'$') {
        *pos += 1;
        if *pos < tokens.len() && tokens[*pos].is_ident() {
            let end = tokens[*pos].end;
            *pos += 1;
            Some(end)
        } else {
            Some(tok.end)
        }
    } else {
        *pos += 1;
        Some(tok.end)
    }
}

/// Parses a GraphQL type expression (`Named`, `Named!`, `[Named!]!`, `[[Named]]`)
/// returning `(optional_non_scalar_ref, end_byte)`.
fn parse_graphql_type_expr(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
) -> (Option<(String, usize)>, usize) {
    let mut open_brackets = 0usize;
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    while *pos < tokens.len() && tokens[*pos].is_punct(b'[') {
        open_brackets += 1;
        last_end = tokens[*pos].end;
        *pos += 1;
    }
    let named = if *pos < tokens.len() && tokens[*pos].is_ident() {
        let tok = tokens[*pos];
        let name = tok.text(source);
        last_end = tok.end;
        *pos += 1;
        (!is_graphql_scalar(name)).then(|| (name.to_owned(), line_of(line_starts, tok.start)))
    } else {
        None
    };
    while *pos < tokens.len() && tokens[*pos].is_punct(b'!') {
        last_end = tokens[*pos].end;
        *pos += 1;
    }
    while open_brackets > 0 && *pos < tokens.len() {
        if tokens[*pos].is_punct(b']') {
            open_brackets -= 1;
            last_end = tokens[*pos].end;
            *pos += 1;
            while *pos < tokens.len() && tokens[*pos].is_punct(b'!') {
                last_end = tokens[*pos].end;
                *pos += 1;
            }
        } else {
            break;
        }
    }
    (named, last_end)
}

fn parse_graphql(source: &str, line_starts: &[usize], facts: &mut IdlFacts) {
    let tokens = lex_graphql(source);
    let roots = discover_graphql_roots(source, &tokens);
    let mut pos = 0usize;
    // Tracks non-root `extend type|interface|input|union` blocks:
    // `(extended_name, header_ref_idx, body_refs_start, body_refs_end)` so
    // same-file extensions attach to their local base definition and
    // cross-file extensions (e.g. Apollo Federation subgraphs) tag their body
    // references with the extended type name.
    let mut extend_records: Vec<(String, usize, usize, usize)> = Vec::new();

    while pos < tokens.len() {
        // Skip standalone descriptions before declarations.
        while pos < tokens.len() && tokens[pos].kind == TokKind::Str {
            pos += 1;
        }
        if pos >= tokens.len() {
            break;
        }

        let start_byte = tokens[pos].start;
        let is_extend = if tokens[pos].is_kw(source, "extend") {
            pos += 1;
            true
        } else {
            false
        };
        if pos >= tokens.len() {
            break;
        }

        let kw_tok = tokens[pos];
        if kw_tok.is_kw(source, "schema") {
            pos += 1;
            skip_graphql_directives(&tokens, &mut pos);
            if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                pos += 1;
                while pos < tokens.len() && !tokens[pos].is_punct(b'}') {
                    if tokens[pos].is_ident()
                        && tokens.get(pos + 1).is_some_and(|t| t.is_punct(b':'))
                        && tokens.get(pos + 2).is_some_and(Tok::is_ident)
                    {
                        let target_tok = tokens[pos + 2];
                        let target = target_tok.text(source);
                        if !is_graphql_scalar(target) {
                            facts.references.push(Reference {
                                name: target.to_owned(),
                                from: None,
                                line: line_of(line_starts, target_tok.start),
                                kind: Kind::Reference,
                                qualifier: None,
                                target: None,
                            });
                        }
                        pos += 3;
                    } else {
                        pos += 1;
                    }
                }
                if pos < tokens.len() && tokens[pos].is_punct(b'}') {
                    pos += 1;
                }
            }
            continue;
        }

        if kw_tok.is_kw(source, "directive") {
            pos += 1;
            if pos < tokens.len() && tokens[pos].is_punct(b'@') {
                pos += 1;
            }
            if pos < tokens.len() && tokens[pos].is_ident() {
                pos += 1;
            }
            if pos < tokens.len() && tokens[pos].is_punct(b'(') {
                let mut arg_refs = Vec::new();
                parse_graphql_arg_refs(source, line_starts, &tokens, &mut pos, &mut arg_refs);
                for (ref_name, line) in arg_refs {
                    facts.references.push(Reference {
                        name: ref_name,
                        from: None,
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
            }
            if pos < tokens.len() && tokens[pos].is_kw(source, "repeatable") {
                pos += 1;
            }
            if pos < tokens.len() && tokens[pos].is_kw(source, "on") {
                pos += 1;
                if pos < tokens.len() && tokens[pos].is_punct(b'|') {
                    pos += 1;
                }
                if pos < tokens.len() && tokens[pos].is_ident() {
                    pos += 1;
                }
                while pos + 1 < tokens.len()
                    && tokens[pos].is_punct(b'|')
                    && tokens[pos + 1].is_ident()
                {
                    pos += 2;
                }
            }
            continue;
        }

        // `type` or `interface`
        if kw_tok.is_kw(source, "type") || kw_tok.is_kw(source, "interface") {
            let def_kind = if kw_tok.is_kw(source, "interface") {
                "interface"
            } else {
                "type"
            };
            pos += 1;
            if pos >= tokens.len() || !tokens[pos].is_ident() {
                continue;
            }
            let name_tok = tokens[pos];
            let type_name = name_tok.text(source).to_owned();
            let mut header_end = name_tok.end;
            pos += 1;

            // Optional `implements [&] A [& B ...]`
            let mut implemented = Vec::new();
            if pos < tokens.len() && tokens[pos].is_kw(source, "implements") {
                pos += 1;
                if pos < tokens.len() && tokens[pos].is_punct(b'&') {
                    pos += 1;
                }
                if pos < tokens.len() && tokens[pos].is_ident() {
                    let iface_tok = tokens[pos];
                    let iface = iface_tok.text(source);
                    if !is_graphql_scalar(iface) {
                        implemented.push((iface.to_owned(), line_of(line_starts, iface_tok.start)));
                    }
                    header_end = iface_tok.end;
                    pos += 1;
                    loop {
                        if pos < tokens.len() && tokens[pos].is_punct(b'&') {
                            pos += 1;
                            if pos < tokens.len() && tokens[pos].is_ident() {
                                let t = tokens[pos];
                                let n = t.text(source);
                                if !is_graphql_scalar(n) {
                                    implemented.push((n.to_owned(), line_of(line_starts, t.start)));
                                }
                                header_end = t.end;
                                pos += 1;
                                continue;
                            }
                            break;
                        }
                        // Legacy comma-separated `implements A, B` (commas stripped by lexer).
                        if pos < tokens.len()
                            && tokens[pos].is_ident()
                            && !is_graphql_top_keyword(tokens[pos].text(source))
                        {
                            let t = tokens[pos];
                            let n = t.text(source);
                            if !is_graphql_scalar(n) {
                                implemented.push((n.to_owned(), line_of(line_starts, t.start)));
                            }
                            header_end = t.end;
                            pos += 1;
                            continue;
                        }
                        break;
                    }
                }
            }

            if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                header_end = dir_end;
            }

            let root_op_kind = (def_kind == "type")
                .then(|| roots.get(type_name.as_str()).copied())
                .flatten();

            let mut extend_header_idx = None;
            let owner = if is_extend {
                let idx = facts.references.len();
                facts.references.push(Reference {
                    name: type_name.clone(),
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                if root_op_kind.is_none() {
                    extend_header_idx = Some(idx);
                }
                None
            } else {
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: type_name.clone(),
                    kind: def_kind.to_owned(),
                    path: type_name.clone(),
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                Some(def_id)
            };

            let body_refs_start = facts.references.len();
            for (iface, line) in implemented {
                facts.references.push(Reference {
                    name: iface,
                    from: owner,
                    line,
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
            }

            if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                pos += 1;
                let end_byte = parse_graphql_object_fields(
                    source,
                    line_starts,
                    &tokens,
                    &mut pos,
                    &type_name,
                    owner,
                    root_op_kind,
                    facts,
                );
                if let Some(def_id) = owner {
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                }
            }
            if let Some(hdr_idx) = extend_header_idx {
                extend_records.push((type_name, hdr_idx, body_refs_start, facts.references.len()));
            }
            continue;
        }

        // `input Foo { ... }`
        if kw_tok.is_kw(source, "input") {
            pos += 1;
            if pos >= tokens.len() || !tokens[pos].is_ident() {
                continue;
            }
            let name_tok = tokens[pos];
            let input_name = name_tok.text(source).to_owned();
            let mut header_end = name_tok.end;
            pos += 1;
            if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                header_end = dir_end;
            }
            let mut extend_header_idx = None;
            let owner = if is_extend {
                let idx = facts.references.len();
                facts.references.push(Reference {
                    name: input_name.clone(),
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                extend_header_idx = Some(idx);
                None
            } else {
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: input_name.clone(),
                    kind: "input".to_owned(),
                    path: input_name.clone(),
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                Some(def_id)
            };
            let body_refs_start = facts.references.len();
            if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                pos += 1;
                let end_byte = parse_graphql_input_fields(
                    source,
                    line_starts,
                    &tokens,
                    &mut pos,
                    owner,
                    facts,
                );
                if let Some(def_id) = owner {
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                }
            }
            if let Some(hdr_idx) = extend_header_idx {
                extend_records.push((input_name, hdr_idx, body_refs_start, facts.references.len()));
            }
            continue;
        }

        // `enum Status { ... }`
        if kw_tok.is_kw(source, "enum") {
            pos += 1;
            if pos >= tokens.len() || !tokens[pos].is_ident() {
                continue;
            }
            let name_tok = tokens[pos];
            let enum_name = name_tok.text(source).to_owned();
            let mut header_end = name_tok.end;
            pos += 1;
            if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                header_end = dir_end;
            }
            let end_byte = if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                skip_balanced(&tokens, &mut pos, b'{', b'}')
            } else {
                header_end
            };
            if is_extend {
                let hdr_idx = facts.references.len();
                facts.references.push(Reference {
                    name: enum_name.clone(),
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                let body_end = facts.references.len();
                extend_records.push((enum_name, hdr_idx, body_end, body_end));
            } else {
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end,
                    name: enum_name.clone(),
                    kind: "enum".to_owned(),
                    path: enum_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
            }
            continue;
        }

        // `union SearchResult = Order | Invoice`
        if kw_tok.is_kw(source, "union") {
            pos += 1;
            if pos >= tokens.len() || !tokens[pos].is_ident() {
                continue;
            }
            let name_tok = tokens[pos];
            let union_name = name_tok.text(source).to_owned();
            let mut header_end = name_tok.end;
            pos += 1;
            if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                header_end = dir_end;
            }
            let mut end_byte = header_end;
            let mut members = Vec::new();
            if pos < tokens.len() && tokens[pos].is_punct(b'=') {
                pos += 1;
                if pos < tokens.len() && tokens[pos].is_punct(b'|') {
                    pos += 1;
                }
                if pos < tokens.len() && tokens[pos].is_ident() {
                    let m = tokens[pos];
                    let mn = m.text(source);
                    if !is_graphql_scalar(mn) {
                        members.push((mn.to_owned(), line_of(line_starts, m.start)));
                    }
                    end_byte = m.end;
                    pos += 1;
                    while pos + 1 < tokens.len()
                        && tokens[pos].is_punct(b'|')
                        && tokens[pos + 1].is_ident()
                    {
                        pos += 1;
                        let m = tokens[pos];
                        let mn = m.text(source);
                        if !is_graphql_scalar(mn) {
                            members.push((mn.to_owned(), line_of(line_starts, m.start)));
                        }
                        end_byte = m.end;
                        pos += 1;
                    }
                }
            }
            let mut extend_header_idx = None;
            let owner = if is_extend {
                let idx = facts.references.len();
                facts.references.push(Reference {
                    name: union_name.clone(),
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                extend_header_idx = Some(idx);
                None
            } else {
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end,
                    name: union_name.clone(),
                    kind: "union".to_owned(),
                    path: union_name.clone(),
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                Some(def_id)
            };
            let body_refs_start = facts.references.len();
            for (member, line) in members {
                facts.references.push(Reference {
                    name: member,
                    from: owner,
                    line,
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
            }
            if let Some(hdr_idx) = extend_header_idx {
                extend_records.push((union_name, hdr_idx, body_refs_start, facts.references.len()));
            }
            continue;
        }

        // `scalar DateTime`
        if kw_tok.is_kw(source, "scalar") {
            pos += 1;
            if pos >= tokens.len() || !tokens[pos].is_ident() {
                continue;
            }
            let name_tok = tokens[pos];
            let scalar_name = name_tok.text(source).to_owned();
            let mut end_byte = name_tok.end;
            pos += 1;
            if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                end_byte = dir_end;
            }
            if is_extend {
                if !is_graphql_scalar(&scalar_name) {
                    facts.references.push(Reference {
                        name: scalar_name,
                        from: None,
                        line: line_of(line_starts, name_tok.start),
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
            } else if !is_graphql_scalar(&scalar_name) {
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end: end_byte,
                    name: scalar_name.clone(),
                    kind: "scalar".to_owned(),
                    path: scalar_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
            }
            continue;
        }

        // Executable document: `fragment OrderFields on Order { ... }`
        if !is_extend && kw_tok.is_kw(source, "fragment") {
            pos += 1;
            if pos < tokens.len() && tokens[pos].is_ident() {
                let name_tok = tokens[pos];
                let frag_name = name_tok.text(source).to_owned();
                pos += 1;
                let mut on_type = None;
                let mut header_end = name_tok.end;
                if pos < tokens.len() && tokens[pos].is_kw(source, "on") {
                    pos += 1;
                    if pos < tokens.len() && tokens[pos].is_ident() {
                        let t = tokens[pos];
                        let tn = t.text(source);
                        if !is_graphql_scalar(tn) {
                            on_type = Some((tn.to_owned(), line_of(line_starts, t.start)));
                        }
                        header_end = t.end;
                        pos += 1;
                    }
                }
                if let Some(dir_end) = skip_graphql_directives(&tokens, &mut pos) {
                    header_end = dir_end;
                }
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: frag_name.clone(),
                    kind: "fragment".to_owned(),
                    path: frag_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                if let Some((tn, line)) = on_type {
                    facts.references.push(Reference {
                        name: tn,
                        from: Some(def_id),
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
                if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                    let end_byte = scan_graphql_selection_refs(
                        source,
                        line_starts,
                        &tokens,
                        &mut pos,
                        Some(def_id),
                        facts,
                    );
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                }
                continue;
            }
        }

        // Executable document: `query|mutation|subscription [Name]($v: Type) { ... }`
        if !is_extend
            && (kw_tok.is_kw(source, "query")
                || kw_tok.is_kw(source, "mutation")
                || kw_tok.is_kw(source, "subscription"))
        {
            let op_kind = kw_tok.text(source);
            pos += 1;
            let op_name_tok = (pos < tokens.len() && tokens[pos].is_ident()).then(|| {
                let t = tokens[pos];
                pos += 1;
                t
            });
            let mut var_refs = Vec::new();
            if pos < tokens.len() && tokens[pos].is_punct(b'(') {
                parse_graphql_var_refs(source, line_starts, &tokens, &mut pos, &mut var_refs);
            }
            let header_end = skip_graphql_directives(&tokens, &mut pos).unwrap_or_else(|| {
                tokens
                    .get(pos.saturating_sub(1))
                    .map_or(kw_tok.end, |t| t.end)
            });
            let owner = op_name_tok.map(|name_tok| {
                let op_name = name_tok.text(source).to_owned();
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: op_name.clone(),
                    kind: op_kind.to_owned(),
                    path: op_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                def_id
            });
            for (ty, line) in var_refs {
                facts.references.push(Reference {
                    name: ty,
                    from: owner,
                    line,
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
            }
            if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                let end_byte = scan_graphql_selection_refs(
                    source,
                    line_starts,
                    &tokens,
                    &mut pos,
                    owner,
                    facts,
                );
                if let Some(def_id) = owner {
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                }
            }
            continue;
        }

        // Anonymous selection set `{ ... }` or stray token
        if kw_tok.is_punct(b'{') {
            scan_graphql_selection_refs(source, line_starts, &tokens, &mut pos, None, facts);
        } else {
            pos += 1;
        }
    }

    if !extend_records.is_empty() {
        let mut top_defs = HashMap::<&str, Option<usize>>::new();
        for (id, def) in facts.definitions.iter().enumerate() {
            if def.name == def.path {
                top_defs
                    .entry(def.name.as_str())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(id));
            }
        }
        let mut remove_indices = HashSet::<usize>::new();
        for (target_name, hdr_idx, body_start, body_end) in extend_records {
            if let Some(&Some(def_id)) = top_defs.get(target_name.as_str()) {
                for r in &mut facts.references[body_start..body_end] {
                    if r.from.is_none() {
                        r.from = Some(def_id);
                    }
                }
                remove_indices.insert(hdr_idx);
            } else {
                for r in &mut facts.references[body_start..body_end] {
                    if r.from.is_none() && r.qualifier.is_none() {
                        r.qualifier = Some(target_name.clone());
                    }
                }
            }
        }
        if !remove_indices.is_empty() {
            let mut idx = 0usize;
            facts.references.retain(|_| {
                let keep = !remove_indices.contains(&idx);
                idx += 1;
                keep
            });
        }
    }
}

fn parse_graphql_arg_refs(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    out: &mut Vec<(String, usize)>,
) -> usize {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'(') {
        return tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    }
    let mut last_end = tokens[*pos].end;
    *pos += 1;
    while *pos < tokens.len() {
        while *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
            *pos += 1;
        }
        if *pos >= tokens.len() {
            break;
        }
        let tok = tokens[*pos];
        if tok.is_punct(b')') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        if tok.is_ident() {
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                *pos += 1;
                let (named, ty_end) = parse_graphql_type_expr(source, line_starts, tokens, pos);
                last_end = ty_end;
                if let Some(r) = named {
                    out.push(r);
                }
                if *pos < tokens.len() && tokens[*pos].is_punct(b'=') {
                    *pos += 1;
                    if let Some(val_end) = skip_graphql_value(tokens, pos) {
                        last_end = val_end;
                    }
                }
                if let Some(dir_end) = skip_graphql_directives(tokens, pos) {
                    last_end = dir_end;
                }
                continue;
            }
        }
        if tok.is_punct(b'(') {
            last_end = skip_balanced(tokens, pos, b'(', b')');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }
    last_end
}

fn parse_graphql_var_refs(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    out: &mut Vec<(String, usize)>,
) {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'(') {
        return;
    }
    *pos += 1;
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b')') {
            *pos += 1;
            return;
        }
        if tok.is_punct(b'$') {
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_ident() {
                *pos += 1;
            }
            if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                *pos += 1;
                let (named, _) = parse_graphql_type_expr(source, line_starts, tokens, pos);
                if let Some(r) = named {
                    out.push(r);
                }
                if *pos < tokens.len() && tokens[*pos].is_punct(b'=') {
                    *pos += 1;
                    skip_graphql_value(tokens, pos);
                }
                skip_graphql_directives(tokens, pos);
                continue;
            }
        }
        *pos += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_graphql_object_fields(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    type_name: &str,
    owner: Option<usize>,
    root_op_kind: Option<&'static str>,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    while *pos < tokens.len() {
        while *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
            *pos += 1;
        }
        if *pos >= tokens.len() {
            break;
        }
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        if tok.is_ident() {
            let field_tok = tok;
            let field_name = field_tok.text(source).to_owned();
            *pos += 1;
            let mut field_refs = Vec::new();
            let mut field_end = field_tok.end;
            if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
                field_end =
                    parse_graphql_arg_refs(source, line_starts, tokens, pos, &mut field_refs);
            }
            if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                *pos += 1;
                let (ret_type, ty_end) = parse_graphql_type_expr(source, line_starts, tokens, pos);
                field_end = ty_end;
                if let Some(r) = ret_type {
                    field_refs.push(r);
                }
                if let Some(dir_end) = skip_graphql_directives(tokens, pos) {
                    field_end = dir_end;
                }
                let ref_owner = if let Some(op_kind) = root_op_kind {
                    let def_id = facts.definitions.len();
                    facts.definitions.push(Definition {
                        bytes: field_tok.start..field_end,
                        signature_start: field_tok.start,
                        header_end: field_end,
                        name: field_name.clone(),
                        kind: op_kind.to_owned(),
                        path: format!("{type_name}::{field_name}"),
                        start: line_of(line_starts, field_tok.start),
                        end: span_end_line(line_starts, field_tok.start, field_end),
                        declaration: line_of(line_starts, field_tok.start),
                        test: false,
                    });
                    Some(def_id)
                } else {
                    owner
                };
                for (ref_name, line) in field_refs {
                    facts.references.push(Reference {
                        name: ref_name,
                        from: ref_owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
                last_end = field_end;
                continue;
            }
            last_end = field_end;
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }
    last_end
}

fn parse_graphql_input_fields(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    owner: Option<usize>,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    while *pos < tokens.len() {
        while *pos < tokens.len() && tokens[*pos].kind == TokKind::Str {
            *pos += 1;
        }
        if *pos >= tokens.len() {
            break;
        }
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        if tok.is_ident() {
            *pos += 1;
            if *pos < tokens.len() && tokens[*pos].is_punct(b':') {
                *pos += 1;
                let (named, ty_end) = parse_graphql_type_expr(source, line_starts, tokens, pos);
                last_end = ty_end;
                if let Some((ref_name, line)) = named {
                    facts.references.push(Reference {
                        name: ref_name,
                        from: owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
                if *pos < tokens.len() && tokens[*pos].is_punct(b'=') {
                    *pos += 1;
                    if let Some(val_end) = skip_graphql_value(tokens, pos) {
                        last_end = val_end;
                    }
                }
                if let Some(dir_end) = skip_graphql_directives(tokens, pos) {
                    last_end = dir_end;
                }
                continue;
            }
            last_end = tok.end;
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }
    last_end
}

/// Scans an executable GraphQL selection set `{ ... }`, recording fragment
/// spreads (`...OrderFields`) and inline fragment type conditions (`... on Order`).
fn scan_graphql_selection_refs(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    owner: Option<usize>,
    facts: &mut IdlFacts,
) -> usize {
    if *pos >= tokens.len() || !tokens[*pos].is_punct(b'{') {
        return tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    }
    let mut depth = 0usize;
    let mut last_end = tokens[*pos].end;
    while *pos < tokens.len() {
        let tok = tokens[*pos];
        last_end = tok.end;
        *pos += 1;
        if tok.is_punct(b'{') {
            depth += 1;
        } else if tok.is_punct(b'}') {
            depth -= 1;
            if depth == 0 {
                break;
            }
        } else if tok.kind == TokKind::Spread && *pos < tokens.len() && tokens[*pos].is_ident() {
            if tokens[*pos].is_kw(source, "on") {
                *pos += 1;
                if *pos < tokens.len() && tokens[*pos].is_ident() {
                    let t = tokens[*pos];
                    let ty = t.text(source);
                    if !is_graphql_scalar(ty) {
                        facts.references.push(Reference {
                            name: ty.to_owned(),
                            from: owner,
                            line: line_of(line_starts, t.start),
                            kind: Kind::Reference,
                            qualifier: None,
                            target: None,
                        });
                    }
                    last_end = t.end;
                    *pos += 1;
                }
            } else {
                let t = tokens[*pos];
                facts.references.push(Reference {
                    name: t.text(source).to_owned(),
                    from: owner,
                    line: line_of(line_starts, t.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                last_end = t.end;
                *pos += 1;
            }
        }
    }
    last_end
}

// ---------------------------------------------------------------------------
// Prisma (`.prisma`)
// ---------------------------------------------------------------------------

fn is_prisma_scalar(name: &str) -> bool {
    matches!(
        name,
        "String"
            | "Boolean"
            | "Int"
            | "BigInt"
            | "Float"
            | "Decimal"
            | "DateTime"
            | "Json"
            | "Bytes"
            | "Unsupported"
    )
}

fn lex_prisma(source: &str) -> Vec<Tok> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = bom_len(source);
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i += 2;
            if let Some(rel) = source[i..].find("*/") {
                i += rel + 2;
            } else {
                break;
            }
            continue;
        }
        if b == b'"' {
            let start = i;
            i = skip_quoted_bytes(bytes, i, b'"');
            tokens.push(Tok {
                kind: TokKind::Str,
                start,
                end: i,
            });
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        if matches!(
            b,
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b'@' | b'?' | b'.' | b',' | b'=' | b':'
        ) {
            tokens.push(Tok {
                kind: TokKind::Punct(b),
                start: i,
                end: i + 1,
            });
            i += 1;
            continue;
        }
        let start = i;
        if b.is_ascii() {
            i += 1;
            while i < bytes.len()
                && bytes[i].is_ascii()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(
                    bytes[i],
                    b'{' | b'}'
                        | b'('
                        | b')'
                        | b'['
                        | b']'
                        | b'@'
                        | b'?'
                        | b'.'
                        | b','
                        | b'='
                        | b':'
                        | b'"'
                        | b'/'
                )
            {
                i += 1;
            }
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
        tokens.push(Tok {
            kind: TokKind::Other,
            start,
            end: i,
        });
    }
    tokens
}

fn skip_prisma_attribute(tokens: &[Tok], pos: &mut usize) {
    while *pos < tokens.len() && tokens[*pos].is_punct(b'@') {
        *pos += 1;
    }
    if *pos < tokens.len() && tokens[*pos].is_ident() {
        *pos += 1;
        while *pos + 1 < tokens.len() && tokens[*pos].is_punct(b'.') && tokens[*pos + 1].is_ident()
        {
            *pos += 2;
        }
    }
    if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
        skip_balanced(tokens, pos, b'(', b')');
    }
}

fn valid_prisma_sql_table(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 128 || raw != raw.trim() {
        return None;
    }
    let mut parts = raw.split('.');
    let first = parts.next()?;
    let second = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let is_valid_part = |part: &str, min_len: usize| -> bool {
        if part.len() < min_len {
            return false;
        }
        let mut bytes = part.bytes();
        let Some(first_byte) = bytes.next() else {
            return false;
        };
        if !(first_byte.is_ascii_alphabetic() || first_byte == b'_') {
            return false;
        }
        let mut has_alpha = first_byte.is_ascii_alphabetic();
        for b in bytes {
            if b.is_ascii_alphabetic() {
                has_alpha = true;
            } else if !(b.is_ascii_digit() || b == b'_') {
                return false;
            }
        }
        has_alpha
    };
    match second {
        None => is_valid_part(first, 2).then(|| first.to_ascii_lowercase()),
        Some(table) => (is_valid_part(first, 1) && is_valid_part(table, 2)).then(|| {
            format!(
                "{}.{}",
                first.to_ascii_lowercase(),
                table.to_ascii_lowercase()
            )
        }),
    }
}

/// Parses a Prisma block attribute (`@@map("purchase_orders")`,
/// `@@map(name: "purchase_orders")`, `@@schema("app")`, `@@index(...)`, etc.),
/// extracting `@@map` / `@@schema` targets while advancing cleanly past the
/// full attribute.
fn parse_prisma_block_attr(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    mapped_table: &mut Option<(String, usize)>,
    mapped_schema: &mut Option<String>,
) {
    let is_block_attr = tokens.get(*pos).is_some_and(|t| t.is_punct(b'@'))
        && tokens.get(*pos + 1).is_some_and(|t| t.is_punct(b'@'));
    if !is_block_attr {
        skip_prisma_attribute(tokens, pos);
        return;
    }
    *pos += 2;
    let attr_name = if *pos < tokens.len() && tokens[*pos].is_ident() {
        let name = tokens[*pos].text(source);
        *pos += 1;
        while *pos + 1 < tokens.len() && tokens[*pos].is_punct(b'.') && tokens[*pos + 1].is_ident()
        {
            *pos += 2;
        }
        Some(name)
    } else {
        None
    };
    if *pos < tokens.len() && tokens[*pos].is_punct(b'(') {
        if matches!(attr_name, Some("map" | "schema")) {
            let arg_start = *pos + 1;
            let _ = skip_balanced(tokens, pos, b'(', b')');
            let arg_end = pos.saturating_sub(1);
            if arg_start < arg_end {
                // Accept `@@map("purchase_orders")` or `@@map(name: "purchase_orders")`.
                let str_tok = if tokens[arg_start].kind == TokKind::Str {
                    Some(tokens[arg_start])
                } else if arg_start + 2 < arg_end
                    && tokens[arg_start].is_kw(source, "name")
                    && tokens[arg_start + 1].is_punct(b':')
                    && tokens[arg_start + 2].kind == TokKind::Str
                {
                    Some(tokens[arg_start + 2])
                } else {
                    None
                };
                if let Some(st) = str_tok {
                    let val = unquote_string(st.text(source));
                    if attr_name == Some("map") {
                        *mapped_table = Some((val, line_of(line_starts, st.start)));
                    } else {
                        *mapped_schema = Some(val);
                    }
                }
            }
        } else {
            skip_balanced(tokens, pos, b'(', b')');
        }
    }
}

fn emit_prisma_mapped_table(
    owner: usize,
    mapped_table: Option<(String, usize)>,
    mapped_schema: Option<String>,
    facts: &mut IdlFacts,
) {
    let Some((raw_table, line)) = mapped_table else {
        return;
    };
    let qualified = match mapped_schema {
        Some(schema) if !schema.is_empty() && !raw_table.contains('.') => {
            format!("{schema}.{raw_table}")
        }
        _ => raw_table,
    };
    if let Some(table) = valid_prisma_sql_table(&qualified) {
        facts.references.push(Reference {
            name: table,
            from: Some(owner),
            line,
            kind: Kind::Data,
            qualifier: None,
            target: None,
        });
    }
}

fn parse_prisma_enum_body(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    owner: usize,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    let mut mapped_table: Option<(String, usize)> = None;
    let mut mapped_schema: Option<String> = None;

    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            break;
        }
        if tok.is_punct(b'@') {
            parse_prisma_block_attr(
                source,
                line_starts,
                tokens,
                pos,
                &mut mapped_table,
                &mut mapped_schema,
            );
            last_end = tokens
                .get(pos.saturating_sub(1))
                .map_or(last_end, |t| t.end);
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }

    emit_prisma_mapped_table(owner, mapped_table, mapped_schema, facts);
    last_end
}

fn parse_prisma(source: &str, line_starts: &[usize], facts: &mut IdlFacts) {
    let tokens = lex_prisma(source);
    let mut pos = 0usize;

    while pos < tokens.len() {
        let tok = tokens[pos];
        // Skip `datasource` and `generator` blocks completely.
        if tok.is_kw(source, "datasource") || tok.is_kw(source, "generator") {
            pos += 1;
            if pos < tokens.len() && tokens[pos].is_ident() {
                pos += 1;
            }
            if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                skip_balanced(&tokens, &mut pos, b'{', b'}');
            }
            continue;
        }

        let kind = if tok.is_kw(source, "model") {
            Some("model")
        } else if tok.is_kw(source, "enum") {
            Some("enum")
        } else if tok.is_kw(source, "type") {
            Some("type")
        } else if tok.is_kw(source, "view") {
            Some("view")
        } else {
            None
        };

        if let Some(kind) = kind {
            let start_byte = tok.start;
            pos += 1;
            if pos < tokens.len() && tokens[pos].is_ident() {
                let name_tok = tokens[pos];
                let name = name_tok.text(source).to_owned();
                let header_end = name_tok.end;
                pos += 1;
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: name.clone(),
                    kind: kind.to_owned(),
                    path: name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                if pos < tokens.len() && tokens[pos].is_punct(b'{') {
                    pos += 1;
                    let end_byte = if kind == "enum" {
                        parse_prisma_enum_body(
                            source,
                            line_starts,
                            &tokens,
                            &mut pos,
                            def_id,
                            facts,
                        )
                    } else {
                        parse_prisma_fields(source, line_starts, &tokens, &mut pos, def_id, facts)
                    };
                    facts.definitions[def_id].bytes = start_byte..end_byte;
                    facts.definitions[def_id].end =
                        span_end_line(line_starts, start_byte, end_byte);
                }
                continue;
            }
        }

        if tok.is_punct(b'{') {
            skip_balanced(&tokens, &mut pos, b'{', b'}');
        } else {
            pos += 1;
        }
    }
}

fn parse_prisma_fields(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    owner: usize,
    facts: &mut IdlFacts,
) -> usize {
    let mut last_end = tokens.get(pos.saturating_sub(1)).map_or(0, |tok| tok.end);
    let mut mapped_table: Option<(String, usize)> = None;
    let mut mapped_schema: Option<String> = None;

    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            break;
        }
        // Block attribute `@@index(...)`, `@@map(...)`, `@@schema(...)`, etc.
        if tok.is_punct(b'@') {
            parse_prisma_block_attr(
                source,
                line_starts,
                tokens,
                pos,
                &mut mapped_table,
                &mut mapped_schema,
            );
            last_end = tokens
                .get(pos.saturating_sub(1))
                .map_or(last_end, |t| t.end);
            continue;
        }
        if tok.is_ident() {
            let field_line = line_of(line_starts, tok.start);
            *pos += 1;
            if *pos < tokens.len()
                && tokens[*pos].is_ident()
                && line_of(line_starts, tokens[*pos].start) == field_line
            {
                let type_tok = tokens[*pos];
                let type_name = type_tok.text(source);
                let type_line = line_of(line_starts, type_tok.start);
                *pos += 1;
                if type_name == "Unsupported" && *pos < tokens.len() && tokens[*pos].is_punct(b'(')
                {
                    skip_balanced(tokens, pos, b'(', b')');
                }
                while *pos < tokens.len()
                    && line_of(line_starts, tokens[*pos].start) == field_line
                    && (tokens[*pos].is_punct(b'[')
                        || tokens[*pos].is_punct(b']')
                        || tokens[*pos].is_punct(b'?'))
                {
                    *pos += 1;
                }
                if !is_prisma_scalar(type_name) {
                    facts.references.push(Reference {
                        name: type_name.to_owned(),
                        from: Some(owner),
                        line: type_line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
                // Consume trailing single-`@` field attributes (`@id`, `@relation(...)`, `@db.Uuid`).
                while *pos < tokens.len()
                    && tokens[*pos].is_punct(b'@')
                    && !tokens.get(*pos + 1).is_some_and(|t| t.is_punct(b'@'))
                {
                    skip_prisma_attribute(tokens, pos);
                }
                last_end = tokens
                    .get(pos.saturating_sub(1))
                    .map_or(last_end, |t| t.end);
                continue;
            }
            // Skip any remaining tokens on this malformed line.
            while *pos < tokens.len()
                && !tokens[*pos].is_punct(b'}')
                && line_of(line_starts, tokens[*pos].start) == field_line
            {
                *pos += 1;
            }
            last_end = tokens
                .get(pos.saturating_sub(1))
                .map_or(last_end, |t| t.end);
            continue;
        }
        if tok.is_punct(b'{') {
            last_end = skip_balanced(tokens, pos, b'{', b'}');
        } else {
            last_end = tok.end;
            *pos += 1;
        }
    }

    emit_prisma_mapped_table(owner, mapped_table, mapped_schema, facts);
    last_end
}

// ---------------------------------------------------------------------------
// OpenAPI 3.x & Swagger 2.x (content-sniffed `.yaml`, `.yml`, `.json`)
// ---------------------------------------------------------------------------

const MAX_JSON_DEPTH: usize = 128;

/// Fast, strict content-sniffed check for OpenAPI 3.x and Swagger 2.x specs in
/// `.yaml`, `.yml`, and `.json` files. Ordinary configuration files
/// (`package.json`, `tsconfig.json`, GitHub workflows, `docker-compose.yml`,
/// Kubernetes manifests, etc.) bail out in microseconds and never match.
pub fn is_openapi_file(file: &str, text: &str) -> bool {
    let Some(ext) = Path::new(file).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let is_yaml = ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml");
    let is_json = ext.eq_ignore_ascii_case("json");
    if !is_yaml && !is_json {
        return false;
    }
    // Fast substring prefilter: avoids scanning ordinary YAML/JSON files.
    if !text.contains("openapi") && !text.contains("swagger") {
        return false;
    }
    let body = &text[bom_len(text)..];
    if is_json || body.trim_start().starts_with('{') {
        is_openapi_json(body)
    } else {
        is_openapi_yaml(body)
    }
}

fn is_openapi_3_version(val: &str) -> bool {
    val.starts_with("3.") && val.as_bytes().get(2).is_some_and(u8::is_ascii_digit)
}

fn is_swagger_2_version(val: &str) -> bool {
    val.starts_with("2.") && val.as_bytes().get(2).is_some_and(u8::is_ascii_digit)
}

fn is_openapi_yaml(body: &str) -> bool {
    let mut has_spec = false;
    let mut has_structure = false;
    for raw_line in body.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with([' ', '\t', '#']) {
            continue;
        }
        if line == "---" || line.starts_with("--- ") || line.starts_with("---\t") {
            has_spec = false;
            has_structure = false;
            continue;
        }
        if line == "..." || line.starts_with('%') {
            continue;
        }
        let Some((key, rest)) = split_yaml_key_val(line) else {
            continue;
        };
        let val_raw = strip_yaml_inline_comment(rest).trim();
        match key.as_str() {
            "openapi" => {
                if let Some(val) = unquote_yaml_scalar(val_raw)
                    && is_openapi_3_version(&val)
                {
                    has_spec = true;
                }
            }
            "swagger" => {
                if let Some(val) = unquote_yaml_scalar(val_raw)
                    && is_swagger_2_version(&val)
                {
                    has_spec = true;
                }
            }
            "paths" | "webhooks" | "components" | "definitions" => {
                if val_raw.is_empty() || val_raw.starts_with('{') {
                    has_structure = true;
                }
            }
            _ => {}
        }
        if has_spec && has_structure {
            return true;
        }
    }
    false
}

fn is_openapi_json(body: &str) -> bool {
    let mut cur = JsonCursor::new(body);
    cur.skip_ws();
    if cur.peek() != Some(b'{') {
        return false;
    }
    cur.pos += 1;
    let mut has_spec = false;
    let mut has_structure = false;
    loop {
        cur.skip_ws();
        match cur.peek() {
            Some(b'}') | None => break,
            Some(b'"') => {}
            _ => return false,
        }
        let Some((key, _, _)) = cur.parse_string() else {
            return false;
        };
        cur.skip_ws();
        if cur.peek() != Some(b':') {
            return false;
        }
        cur.pos += 1;
        cur.skip_ws();
        match key.as_str() {
            "openapi" => {
                if cur.peek() == Some(b'"') {
                    let Some((val, _, _)) = cur.parse_string() else {
                        return false;
                    };
                    if is_openapi_3_version(&val) {
                        has_spec = true;
                    }
                } else if !cur.skip_value(0) {
                    return false;
                }
            }
            "swagger" => {
                if cur.peek() == Some(b'"') {
                    let Some((val, _, _)) = cur.parse_string() else {
                        return false;
                    };
                    if is_swagger_2_version(&val) {
                        has_spec = true;
                    }
                } else if !cur.skip_value(0) {
                    return false;
                }
            }
            "paths" | "webhooks" | "components" | "definitions" => {
                if cur.peek() == Some(b'{') {
                    has_structure = true;
                    if has_spec {
                        return true;
                    }
                }
                if !cur.skip_value(0) {
                    return false;
                }
            }
            _ => {
                if !cur.skip_value(0) {
                    return false;
                }
            }
        }
        if has_spec && has_structure {
            return true;
        }
        cur.skip_ws();
        match cur.peek() {
            Some(b',') => cur.pos += 1,
            Some(b'}') => break,
            _ => return false,
        }
    }
    has_spec && has_structure
}

/// Extracts a non-trivial path prefix from an OpenAPI 3.x `server.url` or
/// Swagger 2.x `basePath`, stripping scheme/host so host prefixes never pollute
/// route matching.
fn extract_server_base_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_with_query = if let Some(scheme_pos) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_pos + 3..];
        let slash = after_scheme.find('/')?;
        &after_scheme[slash..]
    } else if let Some(after_slashes) = trimmed.strip_prefix("//") {
        let slash = after_slashes.find('/')?;
        &after_slashes[slash..]
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };
    let path_only = path_with_query
        .split(['?', '#'])
        .next()
        .unwrap_or(path_with_query);
    let cleaned = clean_openapi_path(path_only);
    (cleaned != "/").then_some(cleaned)
}

/// Normalizes redundant and trailing slashes while preserving `{param}` names
/// for human-readable OpenAPI endpoint display names.
fn clean_openapi_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let mut segs = Vec::new();
    for seg in without_query.split('/') {
        if !seg.is_empty() {
            segs.push(seg);
        }
    }
    if segs.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segs.join("/"))
    }
}

fn join_openapi_display_path(base: Option<&str>, path_key: &str) -> String {
    let clean_sub = clean_openapi_path(path_key);
    let Some(base) = base.map(clean_openapi_path).filter(|b| b != "/") else {
        return clean_sub;
    };
    if clean_sub == "/" {
        base
    } else {
        format!("{base}{clean_sub}")
    }
}

#[derive(Clone, Debug)]
enum ParsedOpenApiRef {
    /// Internal schema reference (`#/components/schemas/Order` or `#/definitions/Order`).
    InternalSchema(String),
    /// Internal component alias (`#/components/responses/OrderResp`, etc.).
    InternalComponent(String, String),
    /// External relative workspace file with schema fragment.
    ExternalSchema { file: String, name: String },
    /// External relative workspace file without schema fragment.
    ExternalFile(String),
}

fn decode_json_pointer_segment(raw: &str) -> String {
    raw.replace("~1", "/").replace("~0", "~")
}

fn extract_schema_name_from_fragment(frag: &str) -> Option<String> {
    let ptr = frag.strip_prefix('/').unwrap_or(frag);
    if let Some(rest) = ptr.strip_prefix("components/schemas/") {
        let name = rest.split('/').next().unwrap_or("");
        return (!name.is_empty()).then(|| decode_json_pointer_segment(name));
    }
    if let Some(rest) = ptr.strip_prefix("definitions/") {
        let name = rest.split('/').next().unwrap_or("");
        return (!name.is_empty()).then(|| decode_json_pointer_segment(name));
    }
    None
}

fn extract_component_alias_from_fragment(frag: &str) -> Option<(String, String)> {
    let ptr = frag.strip_prefix('/').unwrap_or(frag);
    for section in [
        "responses",
        "requestBodies",
        "parameters",
        "pathItems",
        "callbacks",
    ] {
        let prefix = format!("components/{section}/");
        if let Some(rest) = ptr.strip_prefix(&prefix) {
            let name = rest.split('/').next().unwrap_or("");
            if !name.is_empty() {
                return Some((section.to_owned(), decode_json_pointer_segment(name)));
            }
        }
    }
    None
}

fn extract_internal_path_item_ref(raw_ref: &str) -> Option<String> {
    let frag = raw_ref.trim().strip_prefix('#')?;
    let (sec, name) = extract_component_alias_from_fragment(frag)?;
    (sec == "pathItems").then_some(name)
}

fn is_safe_relative_ref_file(path: &str) -> bool {
    if path.is_empty()
        || path.contains("://")
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
    {
        return false;
    }
    // Reject Windows drive-letter paths like `C:\...` or `C:/...`.
    if path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':' {
        return false;
    }
    true
}

fn parse_openapi_ref(raw: &str) -> Option<ParsedOpenApiRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(frag) = trimmed.strip_prefix('#') {
        if let Some(name) = extract_schema_name_from_fragment(frag) {
            return Some(ParsedOpenApiRef::InternalSchema(name));
        }
        if let Some((section, name)) = extract_component_alias_from_fragment(frag) {
            return Some(ParsedOpenApiRef::InternalComponent(section, name));
        }
        return None;
    }
    let (file_part, frag_part) = match trimmed.split_once('#') {
        Some((file, frag)) => (file.trim(), Some(frag)),
        None => (trimmed, None),
    };
    if !is_safe_relative_ref_file(file_part) {
        return None;
    }
    if let Some(frag) = frag_part
        && let Some(name) = extract_schema_name_from_fragment(frag)
    {
        return Some(ParsedOpenApiRef::ExternalSchema {
            file: file_part.to_owned(),
            name,
        });
    }
    Some(ParsedOpenApiRef::ExternalFile(file_part.to_owned()))
}

struct OpenApiOpRaw {
    path_key: String,
    is_webhook: bool,
    method: HttpMethod,
    operation_id: Option<String>,
    start_byte: usize,
    end_byte: usize,
    header_end: usize,
    start_line: usize,
    end_line: usize,
    refs: Vec<(usize, String)>,
}

struct OpenApiPathItemRaw {
    name: String,
    ops: Vec<OpenApiOpRaw>,
    item_refs: Vec<(usize, String)>,
}

struct OpenApiSchemaRaw {
    name: String,
    start_byte: usize,
    end_byte: usize,
    header_end: usize,
    start_line: usize,
    end_line: usize,
    refs: Vec<(usize, String)>,
}

#[derive(Default)]
struct OpenApiCollected {
    swagger_base_path: Option<String>,
    server_base_path: Option<String>,
    ops: Vec<OpenApiOpRaw>,
    path_items: Vec<OpenApiPathItemRaw>,
    /// `(path_or_webhook_key, target_path_item_name, is_webhook)` when a
    /// `paths:` or `webhooks:` entry references `#/components/pathItems/<Name>`.
    path_item_bindings: Vec<(String, String, bool)>,
    schemas: Vec<OpenApiSchemaRaw>,
    file_refs: Vec<(usize, String)>,
    component_aliases: HashMap<(String, String), Vec<String>>,
}

fn parse_openapi(source: &str, line_starts: &[usize], facts: &mut IdlFacts) {
    let bom = bom_len(source);
    let body = &source[bom..];
    let collected = if body.trim_start().starts_with('{') {
        collect_openapi_json(source, bom, line_starts)
    } else {
        collect_openapi_yaml(source, bom, line_starts)
    };
    finalize_openapi(collected, facts);
}

fn format_webhook_display_name(method: HttpMethod, key: &str) -> String {
    if key.starts_with('/') {
        format!("{} {}", method.as_str(), clean_openapi_path(key))
    } else {
        format!("{} {key}", method.as_str())
    }
}

fn finalize_openapi(collected: OpenApiCollected, facts: &mut IdlFacts) {
    let base_path = collected
        .swagger_base_path
        .as_deref()
        .and_then(extract_server_base_path)
        .or(collected.server_base_path);

    let path_item_has_ops: HashSet<&str> = collected
        .path_items
        .iter()
        .filter(|pi| !pi.ops.is_empty())
        .map(|pi| pi.name.as_str())
        .collect();

    let mut seen_imports = HashSet::<String>::new();
    let mut emit_ref = |owner: Option<usize>,
                        line: usize,
                        raw_ref: &str,
                        facts: &mut IdlFacts,
                        aliases: &HashMap<(String, String), Vec<String>>| {
        let mut stack = vec![(raw_ref.to_owned(), 0u8)];
        let mut visited_aliases = HashSet::<(String, String)>::new();
        while let Some((curr, depth)) = stack.pop() {
            let Some(parsed) = parse_openapi_ref(&curr) else {
                continue;
            };
            match parsed {
                ParsedOpenApiRef::InternalSchema(name) => {
                    facts.references.push(Reference {
                        name,
                        from: owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target: None,
                    });
                }
                ParsedOpenApiRef::InternalComponent(section, name) => {
                    if depth < 4
                        && visited_aliases.insert((section.clone(), name.clone()))
                        && let Some(targets) = aliases.get(&(section, name))
                    {
                        for target in targets {
                            stack.push((target.clone(), depth + 1));
                        }
                    }
                }
                ParsedOpenApiRef::ExternalSchema { file, name } => {
                    if seen_imports.insert(file.clone()) {
                        facts.imports.push(Import {
                            path: file.clone(),
                            line,
                            bindings: BTreeMap::new(),
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        });
                    }
                    facts.references.push(Reference {
                        name,
                        from: owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: Some(file),
                        target: None,
                    });
                }
                ParsedOpenApiRef::ExternalFile(file) => {
                    if seen_imports.insert(file.clone()) {
                        facts.imports.push(Import {
                            path: file,
                            line,
                            bindings: BTreeMap::new(),
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        });
                    }
                }
            }
        }
    };

    for (line, raw_ref) in &collected.file_refs {
        if let Some(pi_name) = extract_internal_path_item_ref(raw_ref)
            && path_item_has_ops.contains(pi_name.as_str())
        {
            continue;
        }
        emit_ref(None, *line, raw_ref, facts, &collected.component_aliases);
    }

    for op in collected.ops {
        let sym_name = op
            .operation_id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| {
                if op.is_webhook {
                    format_webhook_display_name(op.method, &op.path_key)
                } else {
                    let display_path =
                        join_openapi_display_path(base_path.as_deref(), &op.path_key);
                    format!("{} {display_path}", op.method.as_str())
                }
            });
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: op.start_byte..op.end_byte,
            signature_start: op.start_byte,
            header_end: op.header_end,
            name: sym_name.clone(),
            kind: "endpoint".to_owned(),
            path: sym_name,
            start: op.start_line,
            end: op.end_line,
            declaration: op.start_line,
            test: false,
        });
        if !op.is_webhook {
            if let Some(normalized) =
                join_route_paths(base_path.as_deref().unwrap_or(""), &op.path_key)
            {
                facts.routes.push(Route {
                    method: Some(op.method),
                    path: normalized,
                    handler: def_id,
                });
            }
        } else if op.path_key.starts_with('/')
            && !op.path_key.contains("{$")
            && let Some(normalized) = join_route_paths("", &op.path_key)
        {
            facts.routes.push(Route {
                method: Some(op.method),
                path: normalized,
                handler: def_id,
            });
        }
        for (line, raw_ref) in &op.refs {
            emit_ref(
                Some(def_id),
                *line,
                raw_ref,
                facts,
                &collected.component_aliases,
            );
        }
    }

    // Reusable OpenAPI 3.1 `components.pathItems` operations, linked to any
    // `paths:` or `webhooks:` entries that `$ref` them.
    let mut bindings_by_item = HashMap::<&str, Vec<(&str, bool)>>::new();
    for (path_key, item_name, is_webhook) in &collected.path_item_bindings {
        let slot = bindings_by_item.entry(item_name.as_str()).or_default();
        let entry = (path_key.as_str(), *is_webhook);
        if !slot.contains(&entry) {
            slot.push(entry);
        }
    }
    for path_item in collected.path_items {
        let bindings = bindings_by_item
            .get(path_item.name.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for mut op in path_item.ops {
            if !path_item.item_refs.is_empty() {
                op.refs.extend(path_item.item_refs.iter().cloned());
            }
            let sym_name = op
                .operation_id
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| {
                    if let &[(bound_key, is_wh)] = bindings {
                        if is_wh {
                            format_webhook_display_name(op.method, bound_key)
                        } else {
                            let display_path =
                                join_openapi_display_path(base_path.as_deref(), bound_key);
                            format!("{} {display_path}", op.method.as_str())
                        }
                    } else {
                        format!("{} {}", op.method.as_str(), path_item.name)
                    }
                });
            let def_id = facts.definitions.len();
            facts.definitions.push(Definition {
                bytes: op.start_byte..op.end_byte,
                signature_start: op.start_byte,
                header_end: op.header_end,
                name: sym_name.clone(),
                kind: "endpoint".to_owned(),
                path: sym_name,
                start: op.start_line,
                end: op.end_line,
                declaration: op.start_line,
                test: false,
            });
            for &(bound_key, is_wh) in bindings {
                let normalized = if !is_wh {
                    join_route_paths(base_path.as_deref().unwrap_or(""), bound_key)
                } else if bound_key.starts_with('/') && !bound_key.contains("{$") {
                    join_route_paths("", bound_key)
                } else {
                    None
                };
                if let Some(path) = normalized {
                    let route = Route {
                        method: Some(op.method),
                        path,
                        handler: def_id,
                    };
                    if !facts.routes.contains(&route) {
                        facts.routes.push(route);
                    }
                }
            }
            for (line, raw_ref) in &op.refs {
                emit_ref(
                    Some(def_id),
                    *line,
                    raw_ref,
                    facts,
                    &collected.component_aliases,
                );
            }
        }
    }

    for schema in collected.schemas {
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: schema.start_byte..schema.end_byte,
            signature_start: schema.start_byte,
            header_end: schema.header_end,
            name: schema.name.clone(),
            kind: "schema".to_owned(),
            path: schema.name,
            start: schema.start_line,
            end: schema.end_line,
            declaration: schema.start_line,
            test: false,
        });
        for (line, raw_ref) in &schema.refs {
            emit_ref(
                Some(def_id),
                *line,
                raw_ref,
                facts,
                &collected.component_aliases,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAPI YAML line-indentation scanner (zero external crates)
// ---------------------------------------------------------------------------

fn yaml_indent(line: &str) -> usize {
    let mut indent = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => indent += 1,
            b'\t' => indent += 2,
            _ => break,
        }
    }
    indent
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &s[..i],
                _ => {}
            }
        }
        i += 1;
    }
    s
}

fn unquote_yaml_scalar(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        return Some(unquote_string(trimmed));
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return Some(inner.replace("''", "'"));
    }
    Some(trimmed.to_owned())
}

fn is_yaml_block_scalar_header(val_no_comment: &str) -> bool {
    let t = val_no_comment.trim();
    let Some(first) = t.as_bytes().first().copied() else {
        return false;
    };
    if first != b'|' && first != b'>' {
        return false;
    }
    t[1..]
        .bytes()
        .all(|b| matches!(b, b'-' | b'+' | b'1'..=b'9'))
}

/// Parses a YAML mapping key at the start of `trimmed` (`key: rest`, `"key": rest`,
/// or `'key': rest`), returning `(unquoted_key, rest_after_colon)`.
fn split_yaml_key_val(trimmed: &str) -> Option<(String, &str)> {
    let bytes = trimmed.as_bytes();
    let first = *bytes.first()?;
    if first == b'"' {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if bytes[i] == b'"' {
                let key = unquote_string(&trimmed[..=i]);
                let after = &trimmed[i + 1..];
                let after_ws = after.trim_start_matches([' ', '\t']);
                let rest = after_ws.strip_prefix(':')?;
                return Some((key, rest));
            }
            i += 1;
        }
        None
    } else if first == b'\'' {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                let key = trimmed[1..i].replace("''", "'");
                let after = &trimmed[i + 1..];
                let after_ws = after.trim_start_matches([' ', '\t']);
                let rest = after_ws.strip_prefix(':')?;
                return Some((key, rest));
            }
            i += 1;
        }
        None
    } else {
        // Unquoted key: scan until `:` followed by EOL or ASCII whitespace.
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b':' && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t')) {
                let key = trimmed[..i].trim_end();
                if key.is_empty() || key.starts_with(['-', '{', '}', '[', ']', '#']) {
                    return None;
                }
                return Some((key.to_owned(), &trimmed[i + 1..]));
            }
            if bytes[i] == b'#' && i > 0 && bytes[i - 1].is_ascii_whitespace() {
                return None;
            }
            i += 1;
        }
        None
    }
}

/// Parses a YAML scalar starting at `s[pos..]` inside a line or flow mapping,
/// returning `(value, new_pos)`.
fn parse_yaml_inline_scalar(s: &str, mut pos: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos >= bytes.len() {
        return None;
    }
    match bytes[pos] {
        b'"' => {
            let start = pos;
            pos += 1;
            while pos < bytes.len() {
                if bytes[pos] == b'\\' {
                    pos = (pos + 2).min(bytes.len());
                    continue;
                }
                if bytes[pos] == b'"' {
                    let val = unquote_string(&s[start..=pos]);
                    return Some((val, pos + 1));
                }
                pos += 1;
            }
            None
        }
        b'\'' => {
            let start = pos + 1;
            pos += 1;
            while pos < bytes.len() {
                if bytes[pos] == b'\'' {
                    if bytes.get(pos + 1) == Some(&b'\'') {
                        pos += 2;
                        continue;
                    }
                    let val = s[start..pos].replace("''", "'");
                    return Some((val, pos + 1));
                }
                pos += 1;
            }
            None
        }
        b'{' | b'[' | b'}' | b']' | b',' => None,
        _ => {
            let start = pos;
            while pos < bytes.len() {
                let b = bytes[pos];
                if matches!(b, b',' | b'}' | b']') {
                    break;
                }
                if b == b'#' && pos > start && bytes[pos - 1].is_ascii_whitespace() {
                    break;
                }
                pos += 1;
            }
            let raw = s[start..pos].trim_end();
            (!raw.is_empty()).then(|| (raw.to_owned(), pos))
        }
    }
}

/// Extracts every `$ref` scalar on a YAML line, handling block syntax,
/// sequence items (`- $ref: ...`), quoted keys (`"$ref": ...`), and inline
/// flow mappings (`{ $ref: ... }`).
fn extract_yaml_refs_on_line(line: &str, out: &mut Vec<String>) {
    if !line.contains("$ref") {
        return;
    }
    let clean = strip_yaml_inline_comment(line);
    let bytes = clean.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Match quoted `"$ref"` or `'$ref'` followed by `:`
        if (b == b'"' || b == b'\'') && i + 6 <= bytes.len() {
            let quote = b;
            if &bytes[i + 1..i + 5] == b"$ref" && bytes[i + 5] == quote {
                let mut j = i + 6;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len()
                    && bytes[j] == b':'
                    && let Some((val, next)) = parse_yaml_inline_scalar(clean, j + 1)
                {
                    out.push(val);
                    i = next;
                    continue;
                }
            }
            // Skip ordinary quoted string so `$ref` inside a description string isn't matched.
            i += 1;
            while i < bytes.len() {
                if quote == b'"' && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Match unquoted `$ref` preceded by start/whitespace/flow delimiter and followed by `:`
        if bytes[i..].starts_with(b"$ref") {
            let before_ok =
                i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'{' | b',' | b'[' | b'-');
            if before_ok {
                let mut j = i + 4;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len()
                    && bytes[j] == b':'
                    && (j + 1 == bytes.len() || matches!(bytes[j + 1], b' ' | b'\t'))
                    && let Some((val, next)) = parse_yaml_inline_scalar(clean, j + 1)
                {
                    out.push(val);
                    i = next;
                    continue;
                }
            }
        }
        i += 1;
    }
}

/// Extracts a top-level string value for `wanted_key` from a YAML flow mapping
/// (`{ key: val, ... }`) without descending into nested objects.
fn extract_yaml_flow_top_key(flow: &str, wanted_key: &str) -> Option<String> {
    let clean = strip_yaml_inline_comment(flow).trim();
    let bytes = clean.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            b'"' | b'\'' if depth != 1 => {
                let quote = b;
                i += 1;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == quote {
                        if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ if depth == 1 => {
                if matches!(b, b' ' | b'\t' | b',') {
                    i += 1;
                    continue;
                }
                // Parse key at depth 1
                let key_start = i;
                let (key, after_key) = if b == b'"' || b == b'\'' {
                    let quote = b;
                    let mut j = i + 1;
                    let mut found = None;
                    while j < bytes.len() {
                        if quote == b'"' && bytes[j] == b'\\' {
                            j = (j + 2).min(bytes.len());
                            continue;
                        }
                        if bytes[j] == quote {
                            if quote == b'\'' && bytes.get(j + 1) == Some(&b'\'') {
                                j += 2;
                                continue;
                            }
                            let k = if quote == b'"' {
                                unquote_string(&clean[key_start..=j])
                            } else {
                                clean[key_start + 1..j].replace("''", "'")
                            };
                            found = Some((k, j + 1));
                            break;
                        }
                        j += 1;
                    }
                    found?
                } else {
                    let mut j = i;
                    while j < bytes.len() && !matches!(bytes[j], b':' | b',' | b'}' | b']') {
                        j += 1;
                    }
                    (clean[key_start..j].trim().to_owned(), j)
                };
                i = after_key;
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b':' {
                    i += 1;
                    if key == wanted_key {
                        return parse_yaml_inline_scalar(clean, i).map(|(v, _)| v);
                    }
                    // Skip scalar value at depth 1 (nested `{`/`[` handled by loop).
                    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                    if i < bytes.len() && !matches!(bytes[i], b'{' | b'[' | b',' | b'}') {
                        if let Some((_, next)) = parse_yaml_inline_scalar(clean, i) {
                            i = next;
                        } else {
                            i += 1;
                        }
                    }
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn collect_openapi_yaml(source: &str, bom: usize, line_starts: &[usize]) -> OpenApiCollected {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TopSection {
        None,
        Servers,
        Paths,
        Webhooks,
        Components,
        Definitions,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CompSub {
        None,
        Schemas,
        PathItems,
        Alias(&'static str),
    }

    struct ActiveOp {
        path_key: String,
        is_webhook: bool,
        method: HttpMethod,
        operation_id: Option<String>,
        start_byte: usize,
        header_end: usize,
        start_line: usize,
        last_line: usize,
        last_byte: usize,
        op_indent: usize,
        child_indent: Option<usize>,
        refs: Vec<(usize, String)>,
    }

    struct ActivePathItem {
        name: String,
        item_indent: usize,
        method_indent: Option<usize>,
        active_op: Option<ActiveOp>,
        ops: Vec<OpenApiOpRaw>,
        item_refs: Vec<(usize, String)>,
    }

    struct ActiveSchema {
        name: String,
        start_byte: usize,
        header_end: usize,
        start_line: usize,
        last_line: usize,
        last_byte: usize,
        schema_indent: usize,
        refs: Vec<(usize, String)>,
    }

    let mut out = OpenApiCollected::default();

    // Compute per-line `(start_byte, end_byte_no_nl, text)` slices once.
    let mut lines_info: Vec<(usize, usize, &str)> = Vec::with_capacity(line_starts.len());
    for (idx, &start_raw) in line_starts.iter().enumerate() {
        let start = if idx == 0 { bom } else { start_raw };
        let next = line_starts.get(idx + 1).copied().unwrap_or(source.len());
        if start > source.len() || (idx > 0 && start == source.len()) {
            break;
        }
        let mut end = next;
        if end > start && source.as_bytes()[end - 1] == b'\n' {
            end -= 1;
        }
        if end > start && source.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        lines_info.push((start, end, &source[start..end]));
    }

    let mut section = TopSection::None;
    let mut block_scalar_indent: Option<usize> = None;

    // Servers state (first server entry only)
    let mut saw_first_server = false;
    let mut server_item_indent: Option<usize> = None;

    // Paths state
    let mut path_indent: Option<usize> = None;
    let mut current_path: Option<String> = None;
    let mut method_indent: Option<usize> = None;
    let mut path_first_op_idx: usize = 0;
    let mut path_level_refs: Vec<(usize, String)> = Vec::new();
    let mut active_op: Option<ActiveOp> = None;

    // Components / Definitions state
    let mut comp_sub_indent: Option<usize> = None;
    let mut comp_sub = CompSub::None;
    let mut schema_indent: Option<usize> = None;
    let mut active_schema: Option<ActiveSchema> = None;
    let mut path_item_indent: Option<usize> = None;
    let mut active_path_item: Option<ActivePathItem> = None;
    let mut alias_indent: Option<usize> = None;
    let mut active_alias: Option<(String, String)> = None;

    let close_op = |active_op: &mut Option<ActiveOp>, out: &mut OpenApiCollected| {
        if let Some(op) = active_op.take() {
            out.ops.push(OpenApiOpRaw {
                path_key: op.path_key,
                is_webhook: op.is_webhook,
                method: op.method,
                operation_id: op.operation_id,
                start_byte: op.start_byte,
                end_byte: op.last_byte.max(op.header_end),
                header_end: op.header_end,
                start_line: op.start_line,
                end_line: op.last_line.max(op.start_line),
                refs: op.refs,
            });
        }
    };

    let close_path_item_op = |item: &mut ActivePathItem| {
        if let Some(op) = item.active_op.take() {
            item.ops.push(OpenApiOpRaw {
                path_key: op.path_key,
                is_webhook: op.is_webhook,
                method: op.method,
                operation_id: op.operation_id,
                start_byte: op.start_byte,
                end_byte: op.last_byte.max(op.header_end),
                header_end: op.header_end,
                start_line: op.start_line,
                end_line: op.last_line.max(op.start_line),
                refs: op.refs,
            });
        }
    };

    let close_path_item = |active_path_item: &mut Option<ActivePathItem>,
                           out: &mut OpenApiCollected| {
        if let Some(mut item) = active_path_item.take() {
            close_path_item_op(&mut item);
            if item.ops.is_empty() {
                if !item.item_refs.is_empty() {
                    out.component_aliases
                        .entry(("pathItems".to_owned(), item.name))
                        .or_default()
                        .extend(item.item_refs.into_iter().map(|(_, r)| r));
                }
            } else {
                out.path_items.push(OpenApiPathItemRaw {
                    name: item.name,
                    ops: item.ops,
                    item_refs: item.item_refs,
                });
            }
        }
    };

    let flush_path_refs = |path_level_refs: &mut Vec<(usize, String)>,
                           path_first_op_idx: usize,
                           out: &mut OpenApiCollected| {
        if path_level_refs.is_empty() {
            return;
        }
        if out.ops.len() > path_first_op_idx {
            for op in &mut out.ops[path_first_op_idx..] {
                op.refs.extend(path_level_refs.iter().cloned());
            }
        } else {
            out.file_refs.extend(path_level_refs.iter().cloned());
        }
        path_level_refs.clear();
    };

    let close_schema = |active_schema: &mut Option<ActiveSchema>, out: &mut OpenApiCollected| {
        if let Some(schema) = active_schema.take() {
            out.schemas.push(OpenApiSchemaRaw {
                name: schema.name,
                start_byte: schema.start_byte,
                end_byte: schema.last_byte.max(schema.header_end),
                header_end: schema.header_end,
                start_line: schema.start_line,
                end_line: schema.last_line.max(schema.start_line),
                refs: schema.refs,
            });
        }
    };

    let mut line_refs = Vec::<String>::new();

    for (idx, &(line_start, line_end, line)) in lines_info.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = yaml_indent(line);

        // Inside a YAML block scalar (`|` or `>`): advance active span only.
        if let Some(bs_indent) = block_scalar_indent {
            if indent > bs_indent {
                if let Some(op) = active_op.as_mut() {
                    op.last_line = line_no;
                    op.last_byte = line_end;
                }
                if let Some(pi_op) = active_path_item
                    .as_mut()
                    .and_then(|pi| pi.active_op.as_mut())
                {
                    pi_op.last_line = line_no;
                    pi_op.last_byte = line_end;
                }
                if let Some(schema) = active_schema.as_mut() {
                    schema.last_line = line_no;
                    schema.last_byte = line_end;
                }
                continue;
            }
            block_scalar_indent = None;
        }

        if indent == 0 {
            if trimmed == "---"
                || trimmed.starts_with("--- ")
                || trimmed.starts_with("---\t")
                || trimmed == "..."
                || trimmed.starts_with('%')
            {
                continue;
            }
            close_op(&mut active_op, &mut out);
            flush_path_refs(&mut path_level_refs, path_first_op_idx, &mut out);
            close_schema(&mut active_schema, &mut out);
            close_path_item(&mut active_path_item, &mut out);
            current_path = None;
            path_indent = None;
            method_indent = None;
            comp_sub_indent = None;
            comp_sub = CompSub::None;
            schema_indent = None;
            path_item_indent = None;
            alias_indent = None;
            active_alias = None;
            section = TopSection::None;

            let Some((key, rest)) = split_yaml_key_val(trimmed) else {
                continue;
            };
            let val_clean = strip_yaml_inline_comment(rest).trim();
            if is_yaml_block_scalar_header(val_clean) {
                block_scalar_indent = Some(0);
                continue;
            }
            match key.as_str() {
                "basePath" => {
                    if let Some(bp) = unquote_yaml_scalar(val_clean) {
                        out.swagger_base_path = Some(bp);
                    }
                }
                "servers" => {
                    section = TopSection::Servers;
                    saw_first_server = false;
                    server_item_indent = None;
                    // Inline flow form: `servers: [{ url: "/api/v1" }]`
                    if let Some(brace) = val_clean.find('{')
                        && let Some(url) = extract_yaml_flow_top_key(&val_clean[brace..], "url")
                    {
                        out.server_base_path = extract_server_base_path(&url);
                        saw_first_server = true;
                    }
                }
                "paths" => {
                    section = TopSection::Paths;
                }
                "webhooks" => {
                    section = TopSection::Webhooks;
                }
                "components" => {
                    section = TopSection::Components;
                }
                "definitions" => {
                    section = TopSection::Definitions;
                }
                _ => {}
            }
            continue;
        }

        match section {
            TopSection::None => {}
            TopSection::Servers => {
                if saw_first_server {
                    continue;
                }
                if let Some(after_dash) = trimmed
                    .strip_prefix("- ")
                    .or_else(|| trimmed.strip_prefix("-\t"))
                    .or_else(|| (trimmed == "-").then_some(""))
                {
                    match server_item_indent {
                        None => server_item_indent = Some(indent),
                        Some(si) if indent == si => {
                            // Second server entry: stop looking.
                            saw_first_server = true;
                            continue;
                        }
                        _ => continue,
                    }
                    let item = after_dash.trim_start();
                    if let Some(brace) = item.find('{')
                        && let Some(url) = extract_yaml_flow_top_key(&item[brace..], "url")
                    {
                        out.server_base_path = extract_server_base_path(&url);
                        saw_first_server = true;
                    } else if let Some((k, rest)) = split_yaml_key_val(item)
                        && k == "url"
                    {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if let Some(url) = unquote_yaml_scalar(val_clean) {
                            out.server_base_path = extract_server_base_path(&url);
                            saw_first_server = true;
                        }
                    }
                } else if !saw_first_server
                    && let Some(brace) = trimmed.find('{')
                    && let Some(url) = extract_yaml_flow_top_key(&trimmed[brace..], "url")
                {
                    out.server_base_path = extract_server_base_path(&url);
                    saw_first_server = true;
                } else if !saw_first_server
                    && let Some((k, rest)) = split_yaml_key_val(trimmed)
                    && k == "url"
                {
                    let val_clean = strip_yaml_inline_comment(rest).trim();
                    if let Some(url) = unquote_yaml_scalar(val_clean) {
                        out.server_base_path = extract_server_base_path(&url);
                        saw_first_server = true;
                    }
                }
            }
            TopSection::Paths | TopSection::Webhooks => {
                // OpenAPI 3.1 `webhooks:` entries share the `paths:` layout but are
                // keyed by event name rather than a `/` path.
                let webhook = section == TopSection::Webhooks;
                // Close active op if dedented back to or above its indent.
                if let Some(op) = active_op.as_ref()
                    && indent <= op.op_indent
                {
                    close_op(&mut active_op, &mut out);
                }

                let p_indent = *path_indent.get_or_insert(indent);
                if indent < p_indent {
                    flush_path_refs(&mut path_level_refs, path_first_op_idx, &mut out);
                    current_path = None;
                    method_indent = None;
                    continue;
                }
                if indent == p_indent {
                    flush_path_refs(&mut path_level_refs, path_first_op_idx, &mut out);
                    current_path = None;
                    method_indent = None;
                    path_first_op_idx = out.ops.len();
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        } else if key.starts_with('/') || (webhook && !key.starts_with('$')) {
                            if val_clean.starts_with('{') {
                                if let Some(ref_str) = extract_yaml_flow_top_key(val_clean, "$ref")
                                    && let Some(item_name) =
                                        extract_internal_path_item_ref(&ref_str)
                                {
                                    out.path_item_bindings
                                        .push((key.clone(), item_name, webhook));
                                }
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    path_level_refs.push((line_no, r));
                                }
                            }
                            current_path = Some(key);
                        }
                    }
                    continue;
                }

                let Some(path_key) = current_path.as_deref() else {
                    continue;
                };

                if active_op.is_none() {
                    let m_indent = *method_indent.get_or_insert(indent);
                    if indent == m_indent {
                        if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                            let val_clean = strip_yaml_inline_comment(rest).trim();
                            if is_yaml_block_scalar_header(val_clean) {
                                block_scalar_indent = Some(indent);
                                continue;
                            }
                            if let Some(http_method) = HttpMethod::parse(&key) {
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                let op_id = if val_clean.starts_with('{') {
                                    extract_yaml_flow_top_key(val_clean, "operationId")
                                } else {
                                    None
                                };
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                active_op = Some(ActiveOp {
                                    path_key: path_key.to_owned(),
                                    is_webhook: webhook,
                                    method: http_method,
                                    operation_id: op_id,
                                    start_byte,
                                    header_end: line_end,
                                    start_line: line_no,
                                    last_line: line_no,
                                    last_byte: line_end,
                                    op_indent: indent,
                                    child_indent: None,
                                    refs,
                                });
                            } else {
                                // Path-item level key (`$ref`, `parameters`, etc.)
                                if key == "$ref"
                                    && let Some(ref_str) = unquote_yaml_scalar(val_clean)
                                    && let Some(item_name) =
                                        extract_internal_path_item_ref(&ref_str)
                                {
                                    out.path_item_bindings.push((
                                        path_key.to_owned(),
                                        item_name,
                                        webhook,
                                    ));
                                }
                                line_refs.clear();
                                extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    path_level_refs.push((line_no, r));
                                }
                            }
                        }
                    } else if indent > m_indent {
                        // Nested inside path-level `parameters:` / etc.
                        if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                            let val_clean = strip_yaml_inline_comment(rest).trim();
                            if is_yaml_block_scalar_header(val_clean) {
                                block_scalar_indent = Some(indent);
                                continue;
                            }
                        }
                        line_refs.clear();
                        extract_yaml_refs_on_line(trimmed, &mut line_refs);
                        for r in line_refs.drain(..) {
                            path_level_refs.push((line_no, r));
                        }
                    }
                } else if let Some(op) = active_op.as_mut() {
                    op.last_line = line_no;
                    op.last_byte = line_end;
                    let is_direct_child = match op.child_indent {
                        None if !trimmed.starts_with('-') => {
                            op.child_indent = Some(indent);
                            true
                        }
                        Some(ci) => indent == ci,
                        _ => false,
                    };
                    if let Some((k, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                            continue;
                        }
                        if is_direct_child
                            && k == "operationId"
                            && op.operation_id.is_none()
                            && let Some(op_id) = unquote_yaml_scalar(val_clean)
                        {
                            op.operation_id = Some(op_id);
                        }
                    }
                    line_refs.clear();
                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                    for r in line_refs.drain(..) {
                        op.refs.push((line_no, r));
                    }
                }
            }
            TopSection::Components => {
                if let Some(schema) = active_schema.as_ref()
                    && indent <= schema.schema_indent
                {
                    close_schema(&mut active_schema, &mut out);
                }
                if let Some(item) = active_path_item.as_ref()
                    && indent <= item.item_indent
                {
                    close_path_item(&mut active_path_item, &mut out);
                }
                if let Some(ai) = alias_indent
                    && indent <= ai
                {
                    active_alias = None;
                }

                let sub_indent = *comp_sub_indent.get_or_insert(indent);
                if indent < sub_indent {
                    close_schema(&mut active_schema, &mut out);
                    close_path_item(&mut active_path_item, &mut out);
                    schema_indent = None;
                    path_item_indent = None;
                    alias_indent = None;
                    active_alias = None;
                    comp_sub = CompSub::None;
                    continue;
                }
                if indent == sub_indent {
                    close_schema(&mut active_schema, &mut out);
                    close_path_item(&mut active_path_item, &mut out);
                    schema_indent = None;
                    path_item_indent = None;
                    alias_indent = None;
                    active_alias = None;
                    comp_sub = CompSub::None;
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        } else {
                            comp_sub = match key.as_str() {
                                "schemas" => CompSub::Schemas,
                                "pathItems" => CompSub::PathItems,
                                "responses" => CompSub::Alias("responses"),
                                "requestBodies" => CompSub::Alias("requestBodies"),
                                "parameters" => CompSub::Alias("parameters"),
                                _ => CompSub::None,
                            };
                        }
                    }
                    continue;
                }

                match comp_sub {
                    CompSub::None => {}
                    CompSub::Schemas => {
                        let s_indent = *schema_indent.get_or_insert(indent);
                        if indent == s_indent {
                            if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                active_schema = Some(ActiveSchema {
                                    name,
                                    start_byte,
                                    header_end: line_end,
                                    start_line: line_no,
                                    last_line: line_no,
                                    last_byte: line_end,
                                    schema_indent: indent,
                                    refs,
                                });
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(schema) = active_schema.as_mut() {
                            schema.last_line = line_no;
                            schema.last_byte = line_end;
                            if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                    continue;
                                }
                            }
                            line_refs.clear();
                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                            for r in line_refs.drain(..) {
                                schema.refs.push((line_no, r));
                            }
                        }
                    }
                    CompSub::PathItems => {
                        let pi_indent = *path_item_indent.get_or_insert(indent);
                        if indent == pi_indent {
                            if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                let mut item_refs = Vec::new();
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    item_refs.push((line_no, r));
                                }
                                active_path_item = Some(ActivePathItem {
                                    name,
                                    item_indent: indent,
                                    method_indent: None,
                                    active_op: None,
                                    ops: Vec::new(),
                                    item_refs,
                                });
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(item) = active_path_item.as_mut() {
                            if let Some(op) = item.active_op.as_ref()
                                && indent <= op.op_indent
                            {
                                close_path_item_op(item);
                            }
                            if item.active_op.is_none() {
                                let m_indent = *item.method_indent.get_or_insert(indent);
                                if indent == m_indent {
                                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                                        let val_clean = strip_yaml_inline_comment(rest).trim();
                                        if is_yaml_block_scalar_header(val_clean) {
                                            block_scalar_indent = Some(indent);
                                            continue;
                                        }
                                        if let Some(http_method) = HttpMethod::parse(&key) {
                                            let lead_ws = line.len() - trimmed.len();
                                            let start_byte = line_start + lead_ws;
                                            let op_id = if val_clean.starts_with('{') {
                                                extract_yaml_flow_top_key(val_clean, "operationId")
                                            } else {
                                                None
                                            };
                                            line_refs.clear();
                                            extract_yaml_refs_on_line(rest, &mut line_refs);
                                            let refs =
                                                line_refs.drain(..).map(|r| (line_no, r)).collect();
                                            item.active_op = Some(ActiveOp {
                                                path_key: item.name.clone(),
                                                is_webhook: false,
                                                method: http_method,
                                                operation_id: op_id,
                                                start_byte,
                                                header_end: line_end,
                                                start_line: line_no,
                                                last_line: line_no,
                                                last_byte: line_end,
                                                op_indent: indent,
                                                child_indent: None,
                                                refs,
                                            });
                                        } else {
                                            line_refs.clear();
                                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                            for r in line_refs.drain(..) {
                                                item.item_refs.push((line_no, r));
                                            }
                                        }
                                    }
                                } else if indent > m_indent {
                                    if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                        let val_clean = strip_yaml_inline_comment(rest).trim();
                                        if is_yaml_block_scalar_header(val_clean) {
                                            block_scalar_indent = Some(indent);
                                            continue;
                                        }
                                    }
                                    line_refs.clear();
                                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                    for r in line_refs.drain(..) {
                                        item.item_refs.push((line_no, r));
                                    }
                                }
                            } else if let Some(op) = item.active_op.as_mut() {
                                op.last_line = line_no;
                                op.last_byte = line_end;
                                let is_direct_child = match op.child_indent {
                                    None if !trimmed.starts_with('-') => {
                                        op.child_indent = Some(indent);
                                        true
                                    }
                                    Some(ci) => indent == ci,
                                    _ => false,
                                };
                                if let Some((k, rest)) = split_yaml_key_val(trimmed) {
                                    let val_clean = strip_yaml_inline_comment(rest).trim();
                                    if is_yaml_block_scalar_header(val_clean) {
                                        block_scalar_indent = Some(indent);
                                        continue;
                                    }
                                    if is_direct_child
                                        && k == "operationId"
                                        && op.operation_id.is_none()
                                        && let Some(op_id) = unquote_yaml_scalar(val_clean)
                                    {
                                        op.operation_id = Some(op_id);
                                    }
                                }
                                line_refs.clear();
                                extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    op.refs.push((line_no, r));
                                }
                            }
                        }
                    }
                    CompSub::Alias(section_name) => {
                        let a_indent = *alias_indent.get_or_insert(indent);
                        if indent == a_indent {
                            if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                active_alias = Some((section_name.to_owned(), name.clone()));
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                if !line_refs.is_empty() {
                                    out.component_aliases
                                        .entry((section_name.to_owned(), name))
                                        .or_default()
                                        .append(&mut line_refs);
                                }
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(alias_key) = active_alias.as_ref() {
                            if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                    continue;
                                }
                            }
                            line_refs.clear();
                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                            if !line_refs.is_empty() {
                                out.component_aliases
                                    .entry(alias_key.clone())
                                    .or_default()
                                    .append(&mut line_refs);
                            }
                        }
                    }
                }
            }
            TopSection::Definitions => {
                if let Some(schema) = active_schema.as_ref()
                    && indent <= schema.schema_indent
                {
                    close_schema(&mut active_schema, &mut out);
                }
                let s_indent = *schema_indent.get_or_insert(indent);
                if indent == s_indent {
                    if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        let lead_ws = line.len() - trimmed.len();
                        let start_byte = line_start + lead_ws;
                        line_refs.clear();
                        extract_yaml_refs_on_line(rest, &mut line_refs);
                        let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                        active_schema = Some(ActiveSchema {
                            name,
                            start_byte,
                            header_end: line_end,
                            start_line: line_no,
                            last_line: line_no,
                            last_byte: line_end,
                            schema_indent: indent,
                            refs,
                        });
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        }
                    }
                } else if let Some(schema) = active_schema.as_mut() {
                    schema.last_line = line_no;
                    schema.last_byte = line_end;
                    if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                            continue;
                        }
                    }
                    line_refs.clear();
                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                    for r in line_refs.drain(..) {
                        schema.refs.push((line_no, r));
                    }
                }
            }
        }
    }

    close_op(&mut active_op, &mut out);
    flush_path_refs(&mut path_level_refs, path_first_op_idx, &mut out);
    close_schema(&mut active_schema, &mut out);
    close_path_item(&mut active_path_item, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Span-preserving zero-dependency JSON parser for OpenAPI 3.x / Swagger 2.x
// ---------------------------------------------------------------------------

struct JsonCursor<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

enum JsonVal {
    Object(Vec<JsonEntry>),
    Array(Vec<JsonNode>),
    Str(String),
    Other,
}

struct JsonEntry {
    key: String,
    key_start: usize,
    key_end: usize,
    val: JsonNode,
}

struct JsonNode {
    start: usize,
    end: usize,
    val: JsonVal,
}

impl<'a> JsonCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_string(&mut self) -> Option<(String, usize, usize)> {
        if self.peek() != Some(b'"') {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        let content_start = self.pos;
        let mut escaped = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'\\' {
                escaped = true;
                break;
            }
            if b == b'"' {
                let s = self.src[content_start..self.pos].to_owned();
                self.pos += 1;
                return Some((s, start, self.pos));
            }
            if b < 0x20 {
                return None;
            }
            self.pos += 1;
        }
        if !escaped {
            return None;
        }
        let mut out = String::from(&self.src[content_start..self.pos]);
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some((out, start, self.pos));
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let cp = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                if let Some(ch) = char::from_u32(cp) {
                                    out.push(ch);
                                }
                            }
                        } else if let Some(ch) = char::from_u32(u32::from(code)) {
                            out.push(ch);
                        }
                    }
                    _ => out.push(esc as char),
                }
            } else if b < 0x20 {
                return None;
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn skip_string(&mut self) -> bool {
        if self.peek() != Some(b'"') {
            return false;
        }
        self.pos += 1;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'\\' {
                self.pos = (self.pos + 2).min(self.bytes.len());
            } else if b == b'"' {
                self.pos += 1;
                return true;
            } else if b < 0x20 {
                return false;
            } else {
                self.pos += 1;
            }
        }
        false
    }

    fn skip_primitive(&mut self) -> bool {
        let start = self.pos;
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            return true;
        }
        if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            return true;
        }
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            return true;
        }
        if matches!(self.peek(), Some(b'-' | b'0'..=b'9')) {
            self.pos += 1;
            while let Some(b) = self.peek() {
                if matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            return self.pos > start;
        }
        false
    }

    fn skip_value(&mut self, depth: usize) -> bool {
        if depth > MAX_JSON_DEPTH {
            return false;
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.skip_string(),
            Some(b'{') => {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    match self.peek() {
                        Some(b'}') => {
                            self.pos += 1;
                            return true;
                        }
                        Some(b'"') => {}
                        _ => return false,
                    }
                    if !self.skip_string() {
                        return false;
                    }
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return false;
                    }
                    self.pos += 1;
                    if !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return true;
                    }
                    if !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            _ => self.skip_primitive(),
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonNode> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        let start = self.pos;
        match self.peek()? {
            b'"' => {
                let (s, st, end) = self.parse_string()?;
                Some(JsonNode {
                    start: st,
                    end,
                    val: JsonVal::Str(s),
                })
            }
            b'{' => {
                self.pos += 1;
                let mut entries = Vec::new();
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        break;
                    }
                    let (key, key_start, key_end) = match self.parse_string() {
                        Some(pair) => pair,
                        None => break,
                    };
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        break;
                    }
                    self.pos += 1;
                    let Some(val) = self.parse_value(depth + 1) else {
                        break;
                    };
                    entries.push(JsonEntry {
                        key,
                        key_start,
                        key_end,
                        val,
                    });
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            break;
                        }
                        _ => break,
                    }
                }
                Some(JsonNode {
                    start,
                    end: self.pos,
                    val: JsonVal::Object(entries),
                })
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                    let Some(item) = self.parse_value(depth + 1) else {
                        break;
                    };
                    items.push(item);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => break,
                    }
                }
                Some(JsonNode {
                    start,
                    end: self.pos,
                    val: JsonVal::Array(items),
                })
            }
            _ => {
                if !self.skip_primitive() {
                    return None;
                }
                Some(JsonNode {
                    start,
                    end: self.pos,
                    val: JsonVal::Other,
                })
            }
        }
    }
}

fn collect_json_refs(
    node: &JsonNode,
    bom: usize,
    line_starts: &[usize],
    out: &mut Vec<(usize, String)>,
) {
    match &node.val {
        JsonVal::Object(entries) => {
            for entry in entries {
                if entry.key == "$ref"
                    && let JsonVal::Str(ref_str) = &entry.val.val
                {
                    let line = line_of(line_starts, bom + entry.val.start);
                    out.push((line, ref_str.clone()));
                } else {
                    collect_json_refs(&entry.val, bom, line_starts, out);
                }
            }
        }
        JsonVal::Array(items) => {
            for item in items {
                collect_json_refs(item, bom, line_starts, out);
            }
        }
        JsonVal::Str(_) | JsonVal::Other => {}
    }
}

fn collect_openapi_json(source: &str, bom: usize, line_starts: &[usize]) -> OpenApiCollected {
    let mut out = OpenApiCollected::default();
    let mut cur = JsonCursor::new(&source[bom..]);
    let Some(root) = cur.parse_value(0) else {
        return out;
    };
    let JsonVal::Object(root_entries) = root.val else {
        return out;
    };

    for entry in &root_entries {
        match entry.key.as_str() {
            "basePath" => {
                if let JsonVal::Str(bp) = &entry.val.val {
                    out.swagger_base_path = Some(bp.clone());
                }
            }
            "servers" => {
                if let JsonVal::Array(items) = &entry.val.val
                    && let Some(first) = items.first()
                    && let JsonVal::Object(fields) = &first.val
                {
                    for f in fields {
                        if f.key == "url"
                            && let JsonVal::Str(url) = &f.val.val
                        {
                            out.server_base_path = extract_server_base_path(url);
                            break;
                        }
                    }
                }
            }
            "paths" | "webhooks" => {
                let is_webhook = entry.key == "webhooks";
                if let JsonVal::Object(paths) = &entry.val.val {
                    for path_entry in paths {
                        if !is_webhook && !path_entry.key.starts_with('/') {
                            continue;
                        }
                        let JsonVal::Object(methods) = &path_entry.val.val else {
                            continue;
                        };
                        let path_first_op = out.ops.len();
                        let mut path_refs = Vec::new();
                        for method_entry in methods {
                            if let Some(http_method) = HttpMethod::parse(&method_entry.key)
                                && let JsonVal::Object(op_fields) = &method_entry.val.val
                            {
                                let op_id = op_fields.iter().find_map(|f| {
                                    (f.key == "operationId")
                                        .then(|| match &f.val.val {
                                            JsonVal::Str(s) => Some(s.clone()),
                                            _ => None,
                                        })
                                        .flatten()
                                });
                                let mut refs = Vec::new();
                                collect_json_refs(&method_entry.val, bom, line_starts, &mut refs);
                                let start_byte = bom + method_entry.key_start;
                                let end_byte = bom + method_entry.val.end;
                                let header_end = bom + method_entry.key_end;
                                out.ops.push(OpenApiOpRaw {
                                    path_key: path_entry.key.clone(),
                                    is_webhook,
                                    method: http_method,
                                    operation_id: op_id,
                                    start_byte,
                                    end_byte,
                                    header_end,
                                    start_line: line_of(line_starts, start_byte),
                                    end_line: span_end_line(line_starts, start_byte, end_byte),
                                    refs,
                                });
                            } else if method_entry.key == "$ref"
                                && let JsonVal::Str(ref_str) = &method_entry.val.val
                            {
                                if let Some(item) = extract_internal_path_item_ref(ref_str) {
                                    out.path_item_bindings.push((
                                        path_entry.key.clone(),
                                        item,
                                        is_webhook,
                                    ));
                                }
                                path_refs.push((
                                    line_of(line_starts, bom + method_entry.val.start),
                                    ref_str.clone(),
                                ));
                            } else {
                                collect_json_refs(
                                    &method_entry.val,
                                    bom,
                                    line_starts,
                                    &mut path_refs,
                                );
                            }
                        }
                        if !path_refs.is_empty() {
                            if out.ops.len() > path_first_op {
                                for op in &mut out.ops[path_first_op..] {
                                    op.refs.extend(path_refs.iter().cloned());
                                }
                            } else {
                                out.file_refs.extend(path_refs);
                            }
                        }
                    }
                }
            }
            "components" => {
                if let JsonVal::Object(sections) = &entry.val.val {
                    for sec in sections {
                        let JsonVal::Object(items) = &sec.val.val else {
                            continue;
                        };
                        match sec.key.as_str() {
                            "schemas" => {
                                for schema in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&schema.val, bom, line_starts, &mut refs);
                                    let start_byte = bom + schema.key_start;
                                    let end_byte = bom + schema.val.end;
                                    let header_end = bom + schema.key_end;
                                    out.schemas.push(OpenApiSchemaRaw {
                                        name: schema.key.clone(),
                                        start_byte,
                                        end_byte,
                                        header_end,
                                        start_line: line_of(line_starts, start_byte),
                                        end_line: span_end_line(line_starts, start_byte, end_byte),
                                        refs,
                                    });
                                }
                            }
                            "responses" | "requestBodies" | "parameters" => {
                                for item in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&item.val, bom, line_starts, &mut refs);
                                    if !refs.is_empty() {
                                        out.component_aliases
                                            .entry((sec.key.clone(), item.key.clone()))
                                            .or_default()
                                            .extend(refs.into_iter().map(|(_, r)| r));
                                    }
                                }
                            }
                            "pathItems" => {
                                for item in items {
                                    let JsonVal::Object(methods) = &item.val.val else {
                                        continue;
                                    };
                                    let mut ops = Vec::new();
                                    let mut item_refs = Vec::new();
                                    for method_entry in methods {
                                        let Some(http_method) =
                                            HttpMethod::parse(&method_entry.key)
                                        else {
                                            collect_json_refs(
                                                &method_entry.val,
                                                bom,
                                                line_starts,
                                                &mut item_refs,
                                            );
                                            continue;
                                        };
                                        let JsonVal::Object(op_fields) = &method_entry.val.val
                                        else {
                                            continue;
                                        };
                                        let operation_id = op_fields.iter().find_map(|f| {
                                            match (&*f.key, &f.val.val) {
                                                ("operationId", JsonVal::Str(s)) => Some(s.clone()),
                                                _ => None,
                                            }
                                        });
                                        let mut refs = Vec::new();
                                        collect_json_refs(
                                            &method_entry.val,
                                            bom,
                                            line_starts,
                                            &mut refs,
                                        );
                                        let start_byte = bom + method_entry.key_start;
                                        let end_byte = bom + method_entry.val.end;
                                        ops.push(OpenApiOpRaw {
                                            path_key: item.key.clone(),
                                            is_webhook: false,
                                            method: http_method,
                                            operation_id,
                                            start_byte,
                                            end_byte,
                                            header_end: bom + method_entry.key_end,
                                            start_line: line_of(line_starts, start_byte),
                                            end_line: span_end_line(
                                                line_starts,
                                                start_byte,
                                                end_byte,
                                            ),
                                            refs,
                                        });
                                    }
                                    if ops.is_empty() {
                                        if !item_refs.is_empty() {
                                            out.component_aliases
                                                .entry((sec.key.clone(), item.key.clone()))
                                                .or_default()
                                                .extend(item_refs.into_iter().map(|(_, r)| r));
                                        }
                                    } else {
                                        out.path_items.push(OpenApiPathItemRaw {
                                            name: item.key.clone(),
                                            ops,
                                            item_refs,
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "definitions" => {
                if let JsonVal::Object(defs) = &entry.val.val {
                    for schema in defs {
                        let mut refs = Vec::new();
                        collect_json_refs(&schema.val, bom, line_starts, &mut refs);
                        let start_byte = bom + schema.key_start;
                        let end_byte = bom + schema.val.end;
                        let header_end = bom + schema.key_end;
                        out.schemas.push(OpenApiSchemaRaw {
                            name: schema.key.clone(),
                            start_byte,
                            end_byte,
                            header_end,
                            start_line: line_of(line_starts, start_byte),
                            end_line: span_end_line(line_starts, start_byte, end_byte),
                            refs,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    out
}

// ---------------------------------------------------------------------------
// AsyncAPI 2.x & 3.x (content-sniffed `.yaml`, `.yml`, `.json`)
// ---------------------------------------------------------------------------

/// Fast, strict content-sniffed check for AsyncAPI 2.x and 3.x event-driven
/// specs in `.yaml`, `.yml`, and `.json` files. Ordinary configuration files
/// (`package.json`, `tsconfig.json`, GitHub workflows, `docker-compose.yml`,
/// Kubernetes manifests, OpenAPI/Swagger specs, etc.) bail out in microseconds
/// and never match.
pub fn is_asyncapi_file(file: &str, text: &str) -> bool {
    let Some(ext) = Path::new(file).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let is_yaml = ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml");
    let is_json = ext.eq_ignore_ascii_case("json");
    if !is_yaml && !is_json {
        return false;
    }
    // Fast substring prefilter: avoids scanning ordinary YAML/JSON files.
    if !text.contains("asyncapi") {
        return false;
    }
    let body = &text[bom_len(text)..];
    if is_json || body.trim_start().starts_with('{') {
        is_asyncapi_json(body)
    } else {
        is_asyncapi_yaml(body)
    }
}

fn is_asyncapi_version(val: &str) -> bool {
    (val.starts_with("2.") || val.starts_with("3."))
        && val.as_bytes().get(2).is_some_and(u8::is_ascii_digit)
}

fn is_asyncapi_yaml(body: &str) -> bool {
    let mut has_spec = false;
    let mut has_structure = false;
    for raw_line in body.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with([' ', '\t', '#']) {
            continue;
        }
        if line == "---" || line.starts_with("--- ") || line.starts_with("---\t") {
            has_spec = false;
            has_structure = false;
            continue;
        }
        if line == "..." || line.starts_with('%') {
            continue;
        }
        let Some((key, rest)) = split_yaml_key_val(line) else {
            continue;
        };
        let val_raw = strip_yaml_inline_comment(rest).trim();
        match key.as_str() {
            "asyncapi" => {
                if let Some(val) = unquote_yaml_scalar(val_raw)
                    && is_asyncapi_version(&val)
                {
                    has_spec = true;
                }
            }
            "channels" | "operations" | "components" => {
                if val_raw.is_empty() || val_raw.starts_with('{') {
                    has_structure = true;
                }
            }
            _ => {}
        }
        if has_spec && has_structure {
            return true;
        }
    }
    false
}

fn is_asyncapi_json(body: &str) -> bool {
    let mut cur = JsonCursor::new(body);
    cur.skip_ws();
    if cur.peek() != Some(b'{') {
        return false;
    }
    cur.pos += 1;
    let mut has_spec = false;
    let mut has_structure = false;
    loop {
        cur.skip_ws();
        match cur.peek() {
            Some(b'}') | None => break,
            Some(b'"') => {}
            _ => return false,
        }
        let Some((key, _, _)) = cur.parse_string() else {
            return false;
        };
        cur.skip_ws();
        if cur.peek() != Some(b':') {
            return false;
        }
        cur.pos += 1;
        cur.skip_ws();
        match key.as_str() {
            "asyncapi" => {
                if cur.peek() == Some(b'"') {
                    let Some((val, _, _)) = cur.parse_string() else {
                        return false;
                    };
                    if is_asyncapi_version(&val) {
                        has_spec = true;
                    }
                } else if !cur.skip_value(0) {
                    return false;
                }
            }
            "channels" | "operations" | "components" => {
                if cur.peek() == Some(b'{') {
                    has_structure = true;
                    if has_spec {
                        return true;
                    }
                }
                if !cur.skip_value(0) {
                    return false;
                }
            }
            _ => {
                if !cur.skip_value(0) {
                    return false;
                }
            }
        }
        if has_spec && has_structure {
            return true;
        }
        cur.skip_ws();
        match cur.peek() {
            Some(b',') => cur.pos += 1,
            Some(b'}') => break,
            _ => return false,
        }
    }
    has_spec && has_structure
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum AsyncApiSection {
    Channel,
    Operation,
    Message,
    Schema,
}

impl AsyncApiSection {
    const fn kind_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Operation => "operation",
            Self::Message => "message",
            Self::Schema => "schema",
        }
    }
}

#[derive(Clone, Debug)]
enum ParsedAsyncApiRef {
    InternalTarget {
        section: AsyncApiSection,
        in_components: bool,
        name: String,
    },
    InternalChannelMessage {
        in_components: bool,
        channel: String,
        msg_key: String,
    },
    InternalAlias(String, String),
    ExternalSymbol {
        file: String,
        section: Option<AsyncApiSection>,
        name: String,
    },
    ExternalFile(String),
}

fn parse_asyncapi_internal_fragment(frag: &str) -> Option<ParsedAsyncApiRef> {
    let ptr = frag.strip_prefix('/').unwrap_or(frag);
    let segs: Vec<&str> = ptr.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["components", "schemas", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Schema,
            in_components: true,
            name: decode_json_pointer_segment(name),
        }),
        ["components", "messages", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Message,
            in_components: true,
            name: decode_json_pointer_segment(name),
        }),
        ["components", "channels", ch, "messages", msg_key, ..] => {
            Some(ParsedAsyncApiRef::InternalChannelMessage {
                in_components: true,
                channel: decode_json_pointer_segment(ch),
                msg_key: decode_json_pointer_segment(msg_key),
            })
        }
        ["components", "channels", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Channel,
            in_components: true,
            name: decode_json_pointer_segment(name),
        }),
        ["components", "operations", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Operation,
            in_components: true,
            name: decode_json_pointer_segment(name),
        }),
        [
            "components",
            sec @ ("parameters" | "messageTraits" | "operationTraits" | "replies"
            | "replyAddresses"),
            name,
            ..,
        ] => Some(ParsedAsyncApiRef::InternalAlias(
            (*sec).to_owned(),
            decode_json_pointer_segment(name),
        )),
        ["channels", ch, "messages", msg_key, ..] => {
            Some(ParsedAsyncApiRef::InternalChannelMessage {
                in_components: false,
                channel: decode_json_pointer_segment(ch),
                msg_key: decode_json_pointer_segment(msg_key),
            })
        }
        ["channels", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Channel,
            in_components: false,
            name: decode_json_pointer_segment(name),
        }),
        ["operations", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Operation,
            in_components: false,
            name: decode_json_pointer_segment(name),
        }),
        ["definitions" | "$defs", name, ..] => Some(ParsedAsyncApiRef::InternalTarget {
            section: AsyncApiSection::Schema,
            in_components: true,
            name: decode_json_pointer_segment(name),
        }),
        _ => None,
    }
}

fn parse_asyncapi_ref(raw: &str) -> Option<ParsedAsyncApiRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(frag) = trimmed.strip_prefix('#') {
        return parse_asyncapi_internal_fragment(frag);
    }
    let (file_part, frag_part) = match trimmed.split_once('#') {
        Some((file, frag)) => (file.trim(), Some(frag)),
        None => (trimmed, None),
    };
    if !is_safe_relative_ref_file(file_part) {
        return None;
    }
    if let Some(frag) = frag_part {
        match parse_asyncapi_internal_fragment(frag) {
            Some(ParsedAsyncApiRef::InternalTarget { section, name, .. }) => {
                return Some(ParsedAsyncApiRef::ExternalSymbol {
                    file: file_part.to_owned(),
                    section: Some(section),
                    name,
                });
            }
            Some(ParsedAsyncApiRef::InternalChannelMessage { channel, .. }) => {
                return Some(ParsedAsyncApiRef::ExternalSymbol {
                    file: file_part.to_owned(),
                    section: Some(AsyncApiSection::Channel),
                    name: channel,
                });
            }
            _ => {}
        }
    }
    Some(ParsedAsyncApiRef::ExternalFile(file_part.to_owned()))
}

struct AsyncApiChannelRaw {
    key: String,
    address: Option<String>,
    in_components: bool,
    start_byte: usize,
    end_byte: usize,
    header_end: usize,
    start_line: usize,
    end_line: usize,
    refs: Vec<(usize, String)>,
}

struct AsyncApiOpRaw {
    name: String,
    in_components: bool,
    /// For AsyncAPI 2.x inline `publish`/`subscribe` operations inside a channel:
    /// index into `AsyncApiCollected::channels` so we emit `operation -> channel`.
    enclosing_channel: Option<usize>,
    start_byte: usize,
    end_byte: usize,
    header_end: usize,
    start_line: usize,
    end_line: usize,
    refs: Vec<(usize, String)>,
}

struct AsyncApiComponentRaw {
    section: AsyncApiSection,
    name: String,
    start_byte: usize,
    end_byte: usize,
    header_end: usize,
    start_line: usize,
    end_line: usize,
    refs: Vec<(usize, String)>,
}

#[derive(Default)]
struct AsyncApiCollected {
    channels: Vec<AsyncApiChannelRaw>,
    ops: Vec<AsyncApiOpRaw>,
    messages: Vec<AsyncApiComponentRaw>,
    schemas: Vec<AsyncApiComponentRaw>,
    component_aliases: HashMap<(String, String), Vec<String>>,
    channel_message_aliases: HashMap<(bool, String, String), Vec<String>>,
}

fn parse_asyncapi(source: &str, line_starts: &[usize], facts: &mut IdlFacts) {
    let bom = bom_len(source);
    let body = &source[bom..];
    let collected = if body.trim_start().starts_with('{') {
        collect_asyncapi_json(source, bom, line_starts)
    } else {
        collect_asyncapi_yaml(source, bom, line_starts)
    };
    finalize_asyncapi(collected, facts);
}

fn finalize_asyncapi(collected: AsyncApiCollected, facts: &mut IdlFacts) {
    let mut local_targets = HashMap::<(AsyncApiSection, bool, String), usize>::new();
    let mut channel_def_ids = Vec::with_capacity(collected.channels.len());
    for ch in &collected.channels {
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: ch.start_byte..ch.end_byte,
            signature_start: ch.start_byte,
            header_end: ch.header_end,
            name: ch.key.clone(),
            kind: "channel".to_owned(),
            path: ch.key.clone(),
            start: ch.start_line,
            end: ch.end_line,
            declaration: ch.start_line,
            test: false,
        });
        channel_def_ids.push(def_id);
        local_targets
            .entry((AsyncApiSection::Channel, ch.in_components, ch.key.clone()))
            .or_insert(def_id);
        if let Some(addr) = ch.address.as_deref()
            && !addr.is_empty()
            && addr != ch.key
        {
            facts.channel_addresses.push((def_id, addr.to_owned()));
        }
    }

    let mut op_def_ids = Vec::with_capacity(collected.ops.len());
    for op in &collected.ops {
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: op.start_byte..op.end_byte,
            signature_start: op.start_byte,
            header_end: op.header_end,
            name: op.name.clone(),
            kind: "operation".to_owned(),
            path: op.name.clone(),
            start: op.start_line,
            end: op.end_line,
            declaration: op.start_line,
            test: false,
        });
        op_def_ids.push(def_id);
        local_targets
            .entry((
                AsyncApiSection::Operation,
                op.in_components,
                op.name.clone(),
            ))
            .or_insert(def_id);
    }

    let mut msg_def_ids = Vec::with_capacity(collected.messages.len());
    for msg in &collected.messages {
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: msg.start_byte..msg.end_byte,
            signature_start: msg.start_byte,
            header_end: msg.header_end,
            name: msg.name.clone(),
            kind: msg.section.kind_str().to_owned(),
            path: msg.name.clone(),
            start: msg.start_line,
            end: msg.end_line,
            declaration: msg.start_line,
            test: false,
        });
        msg_def_ids.push(def_id);
        local_targets
            .entry((AsyncApiSection::Message, true, msg.name.clone()))
            .or_insert(def_id);
    }

    let mut schema_def_ids = Vec::with_capacity(collected.schemas.len());
    for schema in &collected.schemas {
        let def_id = facts.definitions.len();
        facts.definitions.push(Definition {
            bytes: schema.start_byte..schema.end_byte,
            signature_start: schema.start_byte,
            header_end: schema.header_end,
            name: schema.name.clone(),
            kind: schema.section.kind_str().to_owned(),
            path: schema.name.clone(),
            start: schema.start_line,
            end: schema.end_line,
            declaration: schema.start_line,
            test: false,
        });
        schema_def_ids.push(def_id);
        local_targets
            .entry((AsyncApiSection::Schema, true, schema.name.clone()))
            .or_insert(def_id);
    }

    let lookup_local =
        |section: AsyncApiSection, in_components: bool, name: &str| -> Option<usize> {
            local_targets
                .get(&(section, in_components, name.to_owned()))
                .or_else(|| local_targets.get(&(section, !in_components, name.to_owned())))
                .copied()
        };

    let mut seen_imports = HashSet::<String>::new();
    let mut emit_ref = |owner: Option<usize>, line: usize, raw_ref: &str, facts: &mut IdlFacts| {
        let mut stack = vec![(raw_ref.to_owned(), 0u8)];
        let mut visited_aliases = HashSet::<String>::new();
        while let Some((curr, depth)) = stack.pop() {
            let Some(parsed) = parse_asyncapi_ref(&curr) else {
                continue;
            };
            match parsed {
                ParsedAsyncApiRef::InternalTarget {
                    section,
                    in_components,
                    name,
                } => {
                    let target = lookup_local(section, in_components, &name);
                    if target.is_some() && target == owner {
                        continue;
                    }
                    facts.references.push(Reference {
                        name,
                        from: owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: None,
                        target,
                    });
                }
                ParsedAsyncApiRef::InternalChannelMessage {
                    in_components,
                    channel,
                    msg_key,
                } => {
                    let alias_token =
                        format!("chmsg:{}:{channel}:{msg_key}", usize::from(in_components));
                    let mut resolved_any = false;
                    if depth < 8
                        && visited_aliases.insert(alias_token)
                        && let Some(targets) = collected.channel_message_aliases.get(&(
                            in_components,
                            channel.clone(),
                            msg_key,
                        ))
                    {
                        for target in targets {
                            stack.push((target.clone(), depth + 1));
                            resolved_any = true;
                        }
                    }
                    if !resolved_any {
                        let target =
                            lookup_local(AsyncApiSection::Channel, in_components, &channel);
                        if !(target.is_some() && target == owner) {
                            facts.references.push(Reference {
                                name: channel,
                                from: owner,
                                line,
                                kind: Kind::Reference,
                                qualifier: None,
                                target,
                            });
                        }
                    }
                }
                ParsedAsyncApiRef::InternalAlias(section, name) => {
                    let alias_token = format!("alias:{section}:{name}");
                    if depth < 8
                        && visited_aliases.insert(alias_token)
                        && let Some(targets) = collected.component_aliases.get(&(section, name))
                    {
                        for target in targets {
                            stack.push((target.clone(), depth + 1));
                        }
                    }
                }
                ParsedAsyncApiRef::ExternalSymbol {
                    file,
                    section,
                    name,
                } => {
                    if seen_imports.insert(file.clone()) {
                        facts.imports.push(Import {
                            path: file.clone(),
                            line,
                            bindings: BTreeMap::new(),
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        });
                    }
                    let qualifier = match section {
                        Some(sec) => format!("{file}#{}", sec.kind_str()),
                        None => file,
                    };
                    facts.references.push(Reference {
                        name,
                        from: owner,
                        line,
                        kind: Kind::Reference,
                        qualifier: Some(qualifier),
                        target: None,
                    });
                }
                ParsedAsyncApiRef::ExternalFile(file) => {
                    if seen_imports.insert(file.clone()) {
                        facts.imports.push(Import {
                            path: file,
                            line,
                            bindings: BTreeMap::new(),
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        });
                    }
                }
            }
        }
    };

    for (ch, &def_id) in collected.channels.iter().zip(&channel_def_ids) {
        for (line, raw_ref) in &ch.refs {
            emit_ref(Some(def_id), *line, raw_ref, facts);
        }
    }

    for (op, &def_id) in collected.ops.iter().zip(&op_def_ids) {
        if let Some(ch_idx) = op.enclosing_channel
            && let Some(&ch_def_id) = channel_def_ids.get(ch_idx)
        {
            facts.references.push(Reference {
                name: collected.channels[ch_idx].key.clone(),
                from: Some(def_id),
                line: op.start_line,
                kind: Kind::Reference,
                qualifier: None,
                target: Some(ch_def_id),
            });
        }
        for (line, raw_ref) in &op.refs {
            emit_ref(Some(def_id), *line, raw_ref, facts);
        }
    }

    for (msg, &def_id) in collected.messages.iter().zip(&msg_def_ids) {
        for (line, raw_ref) in &msg.refs {
            emit_ref(Some(def_id), *line, raw_ref, facts);
        }
    }

    for (schema, &def_id) in collected.schemas.iter().zip(&schema_def_ids) {
        for (line, raw_ref) in &schema.refs {
            emit_ref(Some(def_id), *line, raw_ref, facts);
        }
    }
}

fn collect_asyncapi_yaml(source: &str, bom: usize, line_starts: &[usize]) -> AsyncApiCollected {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TopSection {
        None,
        Channels,
        Operations,
        Components,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CompSub {
        None,
        Messages,
        Schemas,
        Channels,
        Operations,
        Alias(&'static str),
    }

    struct ActiveChannel {
        idx: usize,
        key: String,
        in_components: bool,
        chan_indent: usize,
        child_indent: Option<usize>,
        in_messages: bool,
        msg_key_indent: Option<usize>,
        active_msg_key: Option<String>,
    }

    struct ActiveOp {
        verb: Option<String>,
        channel_key: Option<String>,
        in_components: bool,
        enclosing_channel: Option<usize>,
        operation_id: Option<String>,
        start_byte: usize,
        header_end: usize,
        start_line: usize,
        last_line: usize,
        last_byte: usize,
        op_indent: usize,
        child_indent: Option<usize>,
        refs: Vec<(usize, String)>,
    }

    struct ActiveComponent {
        section: AsyncApiSection,
        name: String,
        start_byte: usize,
        header_end: usize,
        start_line: usize,
        last_line: usize,
        last_byte: usize,
        item_indent: usize,
        refs: Vec<(usize, String)>,
    }

    let mut out = AsyncApiCollected::default();

    let mut lines_info: Vec<(usize, usize, &str)> = Vec::with_capacity(line_starts.len());
    for (idx, &start_raw) in line_starts.iter().enumerate() {
        let start = if idx == 0 { bom } else { start_raw };
        let next = line_starts.get(idx + 1).copied().unwrap_or(source.len());
        if start > source.len() || (idx > 0 && start == source.len()) {
            break;
        }
        let mut end = next;
        if end > start && source.as_bytes()[end - 1] == b'\n' {
            end -= 1;
        }
        if end > start && source.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        lines_info.push((start, end, &source[start..end]));
    }

    let mut section = TopSection::None;
    let mut block_scalar_indent: Option<usize> = None;

    let mut chan_indent: Option<usize> = None;
    let mut active_chan: Option<ActiveChannel> = None;
    let mut op_indent: Option<usize> = None;
    let mut active_op: Option<ActiveOp> = None;

    let mut comp_sub_indent: Option<usize> = None;
    let mut comp_sub = CompSub::None;
    let mut comp_item_indent: Option<usize> = None;
    let mut active_comp: Option<ActiveComponent> = None;
    let mut active_alias: Option<(String, String)> = None;

    let close_op = |active_op: &mut Option<ActiveOp>, out: &mut AsyncApiCollected| {
        if let Some(op) = active_op.take() {
            let name = op
                .operation_id
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| match (op.verb.as_deref(), op.channel_key.as_deref()) {
                    (Some(verb), Some(ch)) => format!("{verb} {ch}"),
                    (Some(verb), None) => verb.to_owned(),
                    (None, Some(ch)) => ch.to_owned(),
                    (None, None) => String::new(),
                });
            if !name.is_empty() {
                out.ops.push(AsyncApiOpRaw {
                    name,
                    in_components: op.in_components,
                    enclosing_channel: op.enclosing_channel,
                    start_byte: op.start_byte,
                    end_byte: op.last_byte.max(op.header_end),
                    header_end: op.header_end,
                    start_line: op.start_line,
                    end_line: op.last_line.max(op.start_line),
                    refs: op.refs,
                });
            }
        }
    };

    let close_comp = |active_comp: &mut Option<ActiveComponent>, out: &mut AsyncApiCollected| {
        if let Some(comp) = active_comp.take() {
            let raw = AsyncApiComponentRaw {
                section: comp.section,
                name: comp.name,
                start_byte: comp.start_byte,
                end_byte: comp.last_byte.max(comp.header_end),
                header_end: comp.header_end,
                start_line: comp.start_line,
                end_line: comp.last_line.max(comp.start_line),
                refs: comp.refs,
            };
            match raw.section {
                AsyncApiSection::Message => out.messages.push(raw),
                AsyncApiSection::Schema => out.schemas.push(raw),
                AsyncApiSection::Channel | AsyncApiSection::Operation => {}
            }
        }
    };

    let mut line_refs = Vec::<String>::new();

    for (idx, &(line_start, line_end, line)) in lines_info.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = yaml_indent(line);

        // Inside a YAML block scalar (`|` or `>`): advance active spans only.
        if let Some(bs_indent) = block_scalar_indent {
            if indent > bs_indent {
                if let Some(ch) = active_chan.as_ref() {
                    out.channels[ch.idx].end_line = line_no;
                    out.channels[ch.idx].end_byte = line_end;
                }
                if let Some(op) = active_op.as_mut() {
                    op.last_line = line_no;
                    op.last_byte = line_end;
                }
                if let Some(comp) = active_comp.as_mut() {
                    comp.last_line = line_no;
                    comp.last_byte = line_end;
                }
                continue;
            }
            block_scalar_indent = None;
        }

        if indent == 0 {
            if trimmed == "---"
                || trimmed.starts_with("--- ")
                || trimmed.starts_with("---\t")
                || trimmed == "..."
                || trimmed.starts_with('%')
            {
                continue;
            }
            close_op(&mut active_op, &mut out);
            close_comp(&mut active_comp, &mut out);
            active_chan = None;
            chan_indent = None;
            op_indent = None;
            comp_sub_indent = None;
            comp_sub = CompSub::None;
            comp_item_indent = None;
            active_alias = None;
            section = TopSection::None;

            let Some((key, rest)) = split_yaml_key_val(trimmed) else {
                continue;
            };
            let val_clean = strip_yaml_inline_comment(rest).trim();
            if is_yaml_block_scalar_header(val_clean) {
                block_scalar_indent = Some(0);
                continue;
            }
            section = match key.as_str() {
                "channels" => TopSection::Channels,
                "operations" => TopSection::Operations,
                "components" => TopSection::Components,
                _ => TopSection::None,
            };
            continue;
        }

        match section {
            TopSection::None => {}
            TopSection::Channels => {
                if let Some(op) = active_op.as_ref()
                    && indent <= op.op_indent
                {
                    close_op(&mut active_op, &mut out);
                }
                if let Some(ch) = active_chan.as_ref()
                    && indent <= ch.chan_indent
                {
                    active_chan = None;
                }

                let c_indent = *chan_indent.get_or_insert(indent);
                if indent < c_indent {
                    active_chan = None;
                    continue;
                }
                if indent == c_indent {
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        let lead_ws = line.len() - trimmed.len();
                        let start_byte = line_start + lead_ws;
                        let address = if val_clean.starts_with('{') {
                            extract_yaml_flow_top_key(val_clean, "address")
                                .filter(|a| !a.is_empty() && a != "null" && a != "~")
                        } else {
                            None
                        };
                        line_refs.clear();
                        extract_yaml_refs_on_line(rest, &mut line_refs);
                        let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                        let ch_idx = out.channels.len();
                        out.channels.push(AsyncApiChannelRaw {
                            key: key.clone(),
                            address,
                            in_components: false,
                            start_byte,
                            end_byte: line_end,
                            header_end: line_end,
                            start_line: line_no,
                            end_line: line_no,
                            refs,
                        });
                        active_chan = Some(ActiveChannel {
                            idx: ch_idx,
                            key,
                            in_components: false,
                            chan_indent: indent,
                            child_indent: None,
                            in_messages: false,
                            msg_key_indent: None,
                            active_msg_key: None,
                        });
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        }
                    }
                    continue;
                }

                let Some(ch) = active_chan.as_mut() else {
                    continue;
                };
                out.channels[ch.idx].end_line = line_no;
                out.channels[ch.idx].end_byte = line_end;

                if let Some(op) = active_op.as_mut() {
                    op.last_line = line_no;
                    op.last_byte = line_end;
                    let is_direct_op_child = match op.child_indent {
                        None if !trimmed.starts_with('-') => {
                            op.child_indent = Some(indent);
                            true
                        }
                        Some(ci) => indent == ci,
                        _ => false,
                    };
                    if let Some((k, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                            continue;
                        }
                        if is_direct_op_child
                            && k == "operationId"
                            && op.operation_id.is_none()
                            && let Some(op_id) = unquote_yaml_scalar(val_clean)
                        {
                            op.operation_id = Some(op_id);
                        }
                    }
                    line_refs.clear();
                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                    for r in line_refs.drain(..) {
                        op.refs.push((line_no, r));
                    }
                    continue;
                }

                let is_direct_chan_child = match ch.child_indent {
                    None if !trimmed.starts_with('-') => {
                        ch.child_indent = Some(indent);
                        true
                    }
                    Some(ci) => indent == ci,
                    _ => false,
                };
                if is_direct_chan_child {
                    ch.in_messages = false;
                    ch.msg_key_indent = None;
                    ch.active_msg_key = None;
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                            continue;
                        }
                        match key.as_str() {
                            "publish" | "subscribe" => {
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                let op_id = if val_clean.starts_with('{') {
                                    extract_yaml_flow_top_key(val_clean, "operationId")
                                } else {
                                    None
                                };
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                active_op = Some(ActiveOp {
                                    verb: Some(key),
                                    channel_key: Some(ch.key.clone()),
                                    in_components: false,
                                    enclosing_channel: Some(ch.idx),
                                    operation_id: op_id,
                                    start_byte,
                                    header_end: line_end,
                                    start_line: line_no,
                                    last_line: line_no,
                                    last_byte: line_end,
                                    op_indent: indent,
                                    child_indent: None,
                                    refs,
                                });
                            }
                            "address" => {
                                if val_clean != "null"
                                    && val_clean != "~"
                                    && let Some(addr) = unquote_yaml_scalar(val_clean)
                                    && !addr.is_empty()
                                {
                                    out.channels[ch.idx].address = Some(addr);
                                }
                            }
                            "messages" => {
                                ch.in_messages = true;
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    out.channels[ch.idx].refs.push((line_no, r));
                                }
                            }
                            _ => {
                                line_refs.clear();
                                extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    out.channels[ch.idx].refs.push((line_no, r));
                                }
                            }
                        }
                    }
                    continue;
                }

                if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                    let val_clean = strip_yaml_inline_comment(rest).trim();
                    if is_yaml_block_scalar_header(val_clean) {
                        block_scalar_indent = Some(indent);
                        continue;
                    }
                }
                if ch.in_messages {
                    let m_indent = *ch.msg_key_indent.get_or_insert(indent);
                    if indent == m_indent {
                        ch.active_msg_key = None;
                        if let Some((msg_key, rest)) = split_yaml_key_val(trimmed) {
                            ch.active_msg_key = Some(msg_key.clone());
                            line_refs.clear();
                            extract_yaml_refs_on_line(rest, &mut line_refs);
                            for r in line_refs.drain(..) {
                                out.channels[ch.idx].refs.push((line_no, r.clone()));
                                out.channel_message_aliases
                                    .entry((ch.in_components, ch.key.clone(), msg_key.clone()))
                                    .or_default()
                                    .push(r);
                            }
                        }
                    } else if indent > m_indent {
                        line_refs.clear();
                        extract_yaml_refs_on_line(trimmed, &mut line_refs);
                        for r in line_refs.drain(..) {
                            out.channels[ch.idx].refs.push((line_no, r.clone()));
                            if let Some(msg_key) = ch.active_msg_key.as_ref() {
                                out.channel_message_aliases
                                    .entry((ch.in_components, ch.key.clone(), msg_key.clone()))
                                    .or_default()
                                    .push(r);
                            }
                        }
                    }
                } else {
                    line_refs.clear();
                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                    for r in line_refs.drain(..) {
                        out.channels[ch.idx].refs.push((line_no, r));
                    }
                }
            }
            TopSection::Operations => {
                if let Some(op) = active_op.as_ref()
                    && indent <= op.op_indent
                {
                    close_op(&mut active_op, &mut out);
                }
                let o_indent = *op_indent.get_or_insert(indent);
                if indent < o_indent {
                    continue;
                }
                if indent == o_indent {
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        let lead_ws = line.len() - trimmed.len();
                        let start_byte = line_start + lead_ws;
                        line_refs.clear();
                        extract_yaml_refs_on_line(rest, &mut line_refs);
                        let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                        active_op = Some(ActiveOp {
                            verb: None,
                            channel_key: None,
                            in_components: false,
                            enclosing_channel: None,
                            operation_id: Some(key),
                            start_byte,
                            header_end: line_end,
                            start_line: line_no,
                            last_line: line_no,
                            last_byte: line_end,
                            op_indent: indent,
                            child_indent: None,
                            refs,
                        });
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        }
                    }
                } else if let Some(op) = active_op.as_mut() {
                    op.last_line = line_no;
                    op.last_byte = line_end;
                    if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                            continue;
                        }
                    }
                    line_refs.clear();
                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                    for r in line_refs.drain(..) {
                        op.refs.push((line_no, r));
                    }
                }
            }
            TopSection::Components => {
                if let Some(comp) = active_comp.as_ref()
                    && indent <= comp.item_indent
                {
                    close_comp(&mut active_comp, &mut out);
                }
                if let Some(op) = active_op.as_ref()
                    && indent <= op.op_indent
                {
                    close_op(&mut active_op, &mut out);
                }
                if let Some(ch) = active_chan.as_ref()
                    && indent <= ch.chan_indent
                {
                    active_chan = None;
                }
                if let Some(ci) = comp_item_indent
                    && indent <= ci
                {
                    active_alias = None;
                }

                let sub_indent = *comp_sub_indent.get_or_insert(indent);
                if indent < sub_indent {
                    close_comp(&mut active_comp, &mut out);
                    close_op(&mut active_op, &mut out);
                    active_chan = None;
                    comp_item_indent = None;
                    active_alias = None;
                    comp_sub = CompSub::None;
                    continue;
                }
                if indent == sub_indent {
                    close_comp(&mut active_comp, &mut out);
                    close_op(&mut active_op, &mut out);
                    active_chan = None;
                    comp_item_indent = None;
                    active_alias = None;
                    comp_sub = CompSub::None;
                    if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                        let val_clean = strip_yaml_inline_comment(rest).trim();
                        if is_yaml_block_scalar_header(val_clean) {
                            block_scalar_indent = Some(indent);
                        } else {
                            comp_sub = match key.as_str() {
                                "messages" => CompSub::Messages,
                                "schemas" => CompSub::Schemas,
                                "channels" => CompSub::Channels,
                                "operations" => CompSub::Operations,
                                "parameters" => CompSub::Alias("parameters"),
                                "messageTraits" => CompSub::Alias("messageTraits"),
                                "operationTraits" => CompSub::Alias("operationTraits"),
                                "replies" => CompSub::Alias("replies"),
                                "replyAddresses" => CompSub::Alias("replyAddresses"),
                                _ => CompSub::None,
                            };
                        }
                    }
                    continue;
                }

                match comp_sub {
                    CompSub::None => {}
                    CompSub::Messages | CompSub::Schemas => {
                        let sec = if comp_sub == CompSub::Messages {
                            AsyncApiSection::Message
                        } else {
                            AsyncApiSection::Schema
                        };
                        let item_ind = *comp_item_indent.get_or_insert(indent);
                        if indent == item_ind {
                            if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                active_comp = Some(ActiveComponent {
                                    section: sec,
                                    name,
                                    start_byte,
                                    header_end: line_end,
                                    start_line: line_no,
                                    last_line: line_no,
                                    last_byte: line_end,
                                    item_indent: indent,
                                    refs,
                                });
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(comp) = active_comp.as_mut() {
                            comp.last_line = line_no;
                            comp.last_byte = line_end;
                            if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                    continue;
                                }
                            }
                            line_refs.clear();
                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                            for r in line_refs.drain(..) {
                                comp.refs.push((line_no, r));
                            }
                        }
                    }
                    CompSub::Channels => {
                        let item_ind = *comp_item_indent.get_or_insert(indent);
                        if indent == item_ind {
                            if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                let address = if val_clean.starts_with('{') {
                                    extract_yaml_flow_top_key(val_clean, "address")
                                        .filter(|a| !a.is_empty() && a != "null" && a != "~")
                                } else {
                                    None
                                };
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                let ch_idx = out.channels.len();
                                out.channels.push(AsyncApiChannelRaw {
                                    key: key.clone(),
                                    address,
                                    in_components: true,
                                    start_byte,
                                    end_byte: line_end,
                                    header_end: line_end,
                                    start_line: line_no,
                                    end_line: line_no,
                                    refs,
                                });
                                active_chan = Some(ActiveChannel {
                                    idx: ch_idx,
                                    key,
                                    in_components: true,
                                    chan_indent: indent,
                                    child_indent: None,
                                    in_messages: false,
                                    msg_key_indent: None,
                                    active_msg_key: None,
                                });
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(ch) = active_chan.as_mut() {
                            out.channels[ch.idx].end_line = line_no;
                            out.channels[ch.idx].end_byte = line_end;
                            let is_direct = match ch.child_indent {
                                None if !trimmed.starts_with('-') => {
                                    ch.child_indent = Some(indent);
                                    true
                                }
                                Some(ci) => indent == ci,
                                _ => false,
                            };
                            if is_direct {
                                ch.in_messages = false;
                                ch.msg_key_indent = None;
                                ch.active_msg_key = None;
                                if let Some((k, rest)) = split_yaml_key_val(trimmed) {
                                    let val_clean = strip_yaml_inline_comment(rest).trim();
                                    if is_yaml_block_scalar_header(val_clean) {
                                        block_scalar_indent = Some(indent);
                                        continue;
                                    }
                                    if k == "address" {
                                        if val_clean != "null"
                                            && val_clean != "~"
                                            && let Some(addr) = unquote_yaml_scalar(val_clean)
                                            && !addr.is_empty()
                                        {
                                            out.channels[ch.idx].address = Some(addr);
                                        }
                                        continue;
                                    }
                                    if k == "messages" {
                                        ch.in_messages = true;
                                        line_refs.clear();
                                        extract_yaml_refs_on_line(rest, &mut line_refs);
                                        for r in line_refs.drain(..) {
                                            out.channels[ch.idx].refs.push((line_no, r));
                                        }
                                        continue;
                                    }
                                }
                                line_refs.clear();
                                extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                for r in line_refs.drain(..) {
                                    out.channels[ch.idx].refs.push((line_no, r));
                                }
                            } else {
                                if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                    let val_clean = strip_yaml_inline_comment(rest).trim();
                                    if is_yaml_block_scalar_header(val_clean) {
                                        block_scalar_indent = Some(indent);
                                        continue;
                                    }
                                }
                                if ch.in_messages {
                                    let m_indent = *ch.msg_key_indent.get_or_insert(indent);
                                    if indent == m_indent {
                                        ch.active_msg_key = None;
                                        if let Some((msg_key, rest)) = split_yaml_key_val(trimmed) {
                                            ch.active_msg_key = Some(msg_key.clone());
                                            line_refs.clear();
                                            extract_yaml_refs_on_line(rest, &mut line_refs);
                                            for r in line_refs.drain(..) {
                                                out.channels[ch.idx]
                                                    .refs
                                                    .push((line_no, r.clone()));
                                                out.channel_message_aliases
                                                    .entry((true, ch.key.clone(), msg_key.clone()))
                                                    .or_default()
                                                    .push(r);
                                            }
                                        }
                                    } else if indent > m_indent {
                                        line_refs.clear();
                                        extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                        for r in line_refs.drain(..) {
                                            out.channels[ch.idx].refs.push((line_no, r.clone()));
                                            if let Some(msg_key) = ch.active_msg_key.as_ref() {
                                                out.channel_message_aliases
                                                    .entry((true, ch.key.clone(), msg_key.clone()))
                                                    .or_default()
                                                    .push(r);
                                            }
                                        }
                                    }
                                } else {
                                    line_refs.clear();
                                    extract_yaml_refs_on_line(trimmed, &mut line_refs);
                                    for r in line_refs.drain(..) {
                                        out.channels[ch.idx].refs.push((line_no, r));
                                    }
                                }
                            }
                        }
                    }
                    CompSub::Operations => {
                        let item_ind = *comp_item_indent.get_or_insert(indent);
                        if indent == item_ind {
                            if let Some((key, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                let lead_ws = line.len() - trimmed.len();
                                let start_byte = line_start + lead_ws;
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                let refs = line_refs.drain(..).map(|r| (line_no, r)).collect();
                                active_op = Some(ActiveOp {
                                    verb: None,
                                    channel_key: None,
                                    in_components: true,
                                    enclosing_channel: None,
                                    operation_id: Some(key),
                                    start_byte,
                                    header_end: line_end,
                                    start_line: line_no,
                                    last_line: line_no,
                                    last_byte: line_end,
                                    op_indent: indent,
                                    child_indent: None,
                                    refs,
                                });
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(op) = active_op.as_mut() {
                            op.last_line = line_no;
                            op.last_byte = line_end;
                            if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                    continue;
                                }
                            }
                            line_refs.clear();
                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                            for r in line_refs.drain(..) {
                                op.refs.push((line_no, r));
                            }
                        }
                    }
                    CompSub::Alias(section_name) => {
                        let a_indent = *comp_item_indent.get_or_insert(indent);
                        if indent == a_indent {
                            if let Some((name, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                active_alias = Some((section_name.to_owned(), name.clone()));
                                line_refs.clear();
                                extract_yaml_refs_on_line(rest, &mut line_refs);
                                if !line_refs.is_empty() {
                                    out.component_aliases
                                        .entry((section_name.to_owned(), name))
                                        .or_default()
                                        .append(&mut line_refs);
                                }
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                }
                            }
                        } else if let Some(alias_key) = active_alias.as_ref() {
                            if let Some((_, rest)) = split_yaml_key_val(trimmed) {
                                let val_clean = strip_yaml_inline_comment(rest).trim();
                                if is_yaml_block_scalar_header(val_clean) {
                                    block_scalar_indent = Some(indent);
                                    continue;
                                }
                            }
                            line_refs.clear();
                            extract_yaml_refs_on_line(trimmed, &mut line_refs);
                            if !line_refs.is_empty() {
                                out.component_aliases
                                    .entry(alias_key.clone())
                                    .or_default()
                                    .append(&mut line_refs);
                            }
                        }
                    }
                }
            }
        }
    }

    close_op(&mut active_op, &mut out);
    close_comp(&mut active_comp, &mut out);
    out
}

fn collect_asyncapi_json_channel(
    ch_entry: &JsonEntry,
    in_components: bool,
    bom: usize,
    line_starts: &[usize],
    out: &mut AsyncApiCollected,
) {
    let start_byte = bom + ch_entry.key_start;
    let end_byte = bom + ch_entry.val.end;
    let header_end = bom + ch_entry.key_end;
    let ch_idx = out.channels.len();
    out.channels.push(AsyncApiChannelRaw {
        key: ch_entry.key.clone(),
        address: None,
        in_components,
        start_byte,
        end_byte,
        header_end,
        start_line: line_of(line_starts, start_byte),
        end_line: span_end_line(line_starts, start_byte, end_byte),
        refs: Vec::new(),
    });
    let JsonVal::Object(fields) = &ch_entry.val.val else {
        return;
    };
    for field in fields {
        match field.key.as_str() {
            "address" => {
                if let JsonVal::Str(addr) = &field.val.val
                    && !addr.is_empty()
                {
                    out.channels[ch_idx].address = Some(addr.clone());
                }
            }
            "publish" | "subscribe" if !in_components => {
                if let JsonVal::Object(op_fields) = &field.val.val {
                    let op_id = op_fields.iter().find_map(|f| {
                        (f.key == "operationId")
                            .then(|| match &f.val.val {
                                JsonVal::Str(s) if !s.trim().is_empty() => Some(s.clone()),
                                _ => None,
                            })
                            .flatten()
                    });
                    let name = op_id.unwrap_or_else(|| format!("{} {}", field.key, ch_entry.key));
                    let mut refs = Vec::new();
                    collect_json_refs(&field.val, bom, line_starts, &mut refs);
                    let op_start = bom + field.key_start;
                    let op_end = bom + field.val.end;
                    let op_hdr = bom + field.key_end;
                    out.ops.push(AsyncApiOpRaw {
                        name,
                        in_components: false,
                        enclosing_channel: Some(ch_idx),
                        start_byte: op_start,
                        end_byte: op_end,
                        header_end: op_hdr,
                        start_line: line_of(line_starts, op_start),
                        end_line: span_end_line(line_starts, op_start, op_end),
                        refs,
                    });
                }
            }
            "messages" => {
                if let JsonVal::Object(msgs) = &field.val.val {
                    for m in msgs {
                        let mut m_refs = Vec::new();
                        collect_json_refs(&m.val, bom, line_starts, &mut m_refs);
                        for (line, r) in m_refs {
                            out.channels[ch_idx].refs.push((line, r.clone()));
                            out.channel_message_aliases
                                .entry((in_components, ch_entry.key.clone(), m.key.clone()))
                                .or_default()
                                .push(r);
                        }
                    }
                } else {
                    collect_json_refs(&field.val, bom, line_starts, &mut out.channels[ch_idx].refs);
                }
            }
            "$ref" => {
                if let JsonVal::Str(r) = &field.val.val {
                    out.channels[ch_idx]
                        .refs
                        .push((line_of(line_starts, bom + field.val.start), r.clone()));
                }
            }
            _ => {
                collect_json_refs(&field.val, bom, line_starts, &mut out.channels[ch_idx].refs);
            }
        }
    }
}

fn collect_asyncapi_json(source: &str, bom: usize, line_starts: &[usize]) -> AsyncApiCollected {
    let mut out = AsyncApiCollected::default();
    let mut cur = JsonCursor::new(&source[bom..]);
    let Some(root) = cur.parse_value(0) else {
        return out;
    };
    let JsonVal::Object(root_entries) = root.val else {
        return out;
    };

    for entry in &root_entries {
        match entry.key.as_str() {
            "channels" => {
                if let JsonVal::Object(channels) = &entry.val.val {
                    for ch_entry in channels {
                        collect_asyncapi_json_channel(ch_entry, false, bom, line_starts, &mut out);
                    }
                }
            }
            "operations" => {
                if let JsonVal::Object(ops) = &entry.val.val {
                    for op_entry in ops {
                        let mut refs = Vec::new();
                        collect_json_refs(&op_entry.val, bom, line_starts, &mut refs);
                        let start_byte = bom + op_entry.key_start;
                        let end_byte = bom + op_entry.val.end;
                        let header_end = bom + op_entry.key_end;
                        out.ops.push(AsyncApiOpRaw {
                            name: op_entry.key.clone(),
                            in_components: false,
                            enclosing_channel: None,
                            start_byte,
                            end_byte,
                            header_end,
                            start_line: line_of(line_starts, start_byte),
                            end_line: span_end_line(line_starts, start_byte, end_byte),
                            refs,
                        });
                    }
                }
            }
            "components" => {
                if let JsonVal::Object(sections) = &entry.val.val {
                    for sec in sections {
                        let JsonVal::Object(items) = &sec.val.val else {
                            continue;
                        };
                        match sec.key.as_str() {
                            "messages" => {
                                for item in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&item.val, bom, line_starts, &mut refs);
                                    let start_byte = bom + item.key_start;
                                    let end_byte = bom + item.val.end;
                                    let header_end = bom + item.key_end;
                                    out.messages.push(AsyncApiComponentRaw {
                                        section: AsyncApiSection::Message,
                                        name: item.key.clone(),
                                        start_byte,
                                        end_byte,
                                        header_end,
                                        start_line: line_of(line_starts, start_byte),
                                        end_line: span_end_line(line_starts, start_byte, end_byte),
                                        refs,
                                    });
                                }
                            }
                            "schemas" => {
                                for item in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&item.val, bom, line_starts, &mut refs);
                                    let start_byte = bom + item.key_start;
                                    let end_byte = bom + item.val.end;
                                    let header_end = bom + item.key_end;
                                    out.schemas.push(AsyncApiComponentRaw {
                                        section: AsyncApiSection::Schema,
                                        name: item.key.clone(),
                                        start_byte,
                                        end_byte,
                                        header_end,
                                        start_line: line_of(line_starts, start_byte),
                                        end_line: span_end_line(line_starts, start_byte, end_byte),
                                        refs,
                                    });
                                }
                            }
                            "channels" => {
                                for ch_entry in items {
                                    collect_asyncapi_json_channel(
                                        ch_entry,
                                        true,
                                        bom,
                                        line_starts,
                                        &mut out,
                                    );
                                }
                            }
                            "operations" => {
                                for op_entry in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&op_entry.val, bom, line_starts, &mut refs);
                                    let start_byte = bom + op_entry.key_start;
                                    let end_byte = bom + op_entry.val.end;
                                    let header_end = bom + op_entry.key_end;
                                    out.ops.push(AsyncApiOpRaw {
                                        name: op_entry.key.clone(),
                                        in_components: true,
                                        enclosing_channel: None,
                                        start_byte,
                                        end_byte,
                                        header_end,
                                        start_line: line_of(line_starts, start_byte),
                                        end_line: span_end_line(line_starts, start_byte, end_byte),
                                        refs,
                                    });
                                }
                            }
                            "parameters" | "messageTraits" | "operationTraits" | "replies"
                            | "replyAddresses" => {
                                for item in items {
                                    let mut refs = Vec::new();
                                    collect_json_refs(&item.val, bom, line_starts, &mut refs);
                                    if !refs.is_empty() {
                                        out.component_aliases
                                            .entry((sec.key.clone(), item.key.clone()))
                                            .or_default()
                                            .extend(refs.into_iter().map(|(_, r)| r));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_idl_extensions_case_insensitively() {
        assert_eq!(
            IdlLanguage::for_file("proto/orders.proto"),
            Some(IdlLanguage::Protobuf)
        );
        assert_eq!(
            IdlLanguage::for_file("api/SCHEMA.PROTO"),
            Some(IdlLanguage::Protobuf)
        );
        assert_eq!(
            IdlLanguage::for_file("schema/orders.graphql"),
            Some(IdlLanguage::GraphQl)
        );
        assert_eq!(
            IdlLanguage::for_file("schema/orders.gql"),
            Some(IdlLanguage::GraphQl)
        );
        assert_eq!(
            IdlLanguage::for_file("prisma/schema.prisma"),
            Some(IdlLanguage::Prisma)
        );
        assert_eq!(IdlLanguage::for_file("src/main.rs"), None);
    }

    #[test]
    fn parses_protobuf_services_rpcs_messages_nested_maps_oneof_and_imports() {
        let src = r#"
syntax = "proto3";
package acme.orders.v1;

import "common/money.proto";
import public "common/address.proto";
import weak 'common/legacy.proto';
option (acme.file_opt) = { nested: { key: "val" } };

service OrderService {
  option deprecated = false;
  rpc CreateOrder(CreateOrderRequest) returns (Order);
  rpc WatchOrders(stream OrderFilter) returns (stream common.OrderEvent) {
    option (google.api.http) = { post: "/v1/orders" };
  }
}

message CreateOrderRequest {
  string customer_id = 1;
  .common.Money total = 2 [deprecated = true];
  repeated Order.LineItem items = 3;
  map<string, LineItem> by_sku = 4;
  oneof payment {
    CreditCard card = 5;
    string cash_ref = 6;
  }
  reserved 99, 100 to 105;
}

message Order {
  message LineItem {
    string sku = 1;
    common.Money price = 2;
  }
  enum Kind {
    KIND_UNSPECIFIED = 0;
    KIND_STANDARD = 1;
  }
  string id = 1;
  OrderStatus status = 2;
  LineItem primary = 3;
  Kind kind = 4;
}

enum OrderStatus {
  ORDER_STATUS_UNSPECIFIED = 0;
  ORDER_STATUS_PAID = 1;
}
"#;
        let facts = parse(IdlLanguage::Protobuf, src);
        assert_eq!(facts.language, IdlLanguage::Protobuf);

        let imports: Vec<(&str, bool)> = facts
            .imports
            .iter()
            .map(|i| (i.path.as_str(), i.reexport))
            .collect();
        assert_eq!(
            imports,
            vec![
                ("common/money.proto", false),
                ("common/address.proto", true),
                ("common/legacy.proto", false),
            ]
        );

        let defs: Vec<(&str, &str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.name.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("OrderService", "OrderService", "service"),
                ("OrderService::CreateOrder", "CreateOrder", "rpc"),
                ("OrderService::WatchOrders", "WatchOrders", "rpc"),
                ("CreateOrderRequest", "CreateOrderRequest", "message"),
                ("Order", "Order", "message"),
                ("Order::LineItem", "LineItem", "message"),
                ("Order::Kind", "Kind", "enum"),
                ("OrderStatus", "OrderStatus", "enum"),
            ]
        );

        let refs_of = |owner_path: &str| -> Vec<(&str, Option<&str>)> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
                .collect()
        };

        assert_eq!(
            refs_of("OrderService::CreateOrder"),
            vec![("CreateOrderRequest", None), ("Order", None)]
        );
        assert_eq!(
            refs_of("OrderService::WatchOrders"),
            vec![("OrderFilter", None), ("OrderEvent", Some("common"))]
        );
        assert_eq!(
            refs_of("CreateOrderRequest"),
            vec![
                ("Money", Some("common")),
                ("LineItem", Some("Order")),
                ("LineItem", None),
                ("CreditCard", None),
            ]
        );
        assert_eq!(refs_of("Order::LineItem"), vec![("Money", Some("common"))]);
        assert_eq!(
            refs_of("Order"),
            vec![("OrderStatus", None), ("LineItem", None), ("Kind", None)]
        );
        // Scalars must never appear as references.
        assert!(!facts.references.iter().any(|r| is_proto_scalar(&r.name)));
    }

    #[test]
    fn parses_graphql_types_root_ops_extensions_unions_scalars_and_block_strings() {
        let src = r#"
"""
Order domain schema.
Contains fake keywords like `type Fake { x: Fake }` inside a block string!
"""
# Leading comment: type Commented { x: Fake }
scalar DateTime @specifiedBy(url: "https://scalars.graphql.org/andimarek/date-time")

interface Node {
  id: ID!
}

enum OrderStatus {
  PENDING
  PAID
}

"""An order record"""
type Order implements Node & Auditable @key(fields: "id") {
  id: ID!
  items(limit: Int = 10): [OrderItem!]!
  status: OrderStatus!
  createdAt: DateTime!
}

input CreateOrderInput {
  customerId: ID!
  items: [OrderItemInput!]! = []
  coupon: CouponCode
}

union SearchResult =
  | Order
  | Invoice

type Query {
  """List orders"""
  orders(filter: OrderFilter, limit: Int = 20): [Order!]!
}

type Mutation {
  createOrder(input: CreateOrderInput!): Order!
}

extend type Subscription {
  orderUpdated(orderId: ID!): Order!
}
"#;
        let facts = parse(IdlLanguage::GraphQl, src);
        assert_eq!(facts.language, IdlLanguage::GraphQl);

        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("DateTime", "scalar"),
                ("Node", "interface"),
                ("OrderStatus", "enum"),
                ("Order", "type"),
                ("CreateOrderInput", "input"),
                ("SearchResult", "union"),
                ("Query", "type"),
                ("Query::orders", "query"),
                ("Mutation", "type"),
                ("Mutation::createOrder", "mutation"),
                ("Subscription::orderUpdated", "subscription"),
            ]
        );

        let refs_of = |owner_path: &str| -> Vec<&str> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| r.name.as_str())
                .collect()
        };

        assert_eq!(
            refs_of("Order"),
            vec!["Node", "Auditable", "OrderItem", "OrderStatus", "DateTime"]
        );
        assert_eq!(
            refs_of("CreateOrderInput"),
            vec!["OrderItemInput", "CouponCode"]
        );
        assert_eq!(refs_of("SearchResult"), vec!["Order", "Invoice"]);
        assert_eq!(refs_of("Query::orders"), vec!["OrderFilter", "Order"]);
        assert_eq!(
            refs_of("Mutation::createOrder"),
            vec!["CreateOrderInput", "Order"]
        );
        assert_eq!(refs_of("Subscription::orderUpdated"), vec!["Order"]);
        // Built-in scalars and comment/block-string decoys must never appear.
        assert!(!facts.references.iter().any(|r| is_graphql_scalar(&r.name)));
        assert!(
            !facts
                .definitions
                .iter()
                .any(|d| d.name == "Fake" || d.name == "Commented")
        );
    }

    #[test]
    fn parses_prisma_models_relations_enums_types_views_and_skips_config_blocks() {
        let src = r#"
// Prisma schema
datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL")
}

generator client {
  provider = "prisma-client-js"
}

/* Block comment: model Fake { x Fake } */
model Order {
  id         Int         @id @default(autoincrement())
  customerId Int
  customer   Customer    @relation(
    fields: [customerId],
    references: [id],
    onDelete: Cascade
  )
  items      OrderItem[]
  shipping   Address?
  status     OrderStatus @default(PENDING)
  rawMeta    Unsupported("jsonb")?
  createdAt  DateTime    @default(now())

  @@index([customerId, status])
  @@map("orders")
}

enum OrderStatus {
  PENDING
  PAID
}

type Address {
  street String
  city   String
  geo    GeoPoint?
}

view ActiveOrder {
  orderId  Int
  customer Customer
}
"#;
        let facts = parse(IdlLanguage::Prisma, src);
        assert_eq!(facts.language, IdlLanguage::Prisma);

        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("Order", "model"),
                ("OrderStatus", "enum"),
                ("Address", "type"),
                ("ActiveOrder", "view"),
            ]
        );

        let refs_of = |owner_path: &str| -> Vec<&str> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| r.name.as_str())
                .collect()
        };

        assert_eq!(
            refs_of("Order"),
            vec!["Customer", "OrderItem", "Address", "OrderStatus", "orders"]
        );
        // `@@map("orders")` links the model to its SQL table as a data reference.
        assert!(
            facts
                .references
                .iter()
                .any(|r| r.name == "orders" && r.kind == Kind::Data)
        );
        assert_eq!(refs_of("Address"), vec!["GeoPoint"]);
        assert_eq!(refs_of("ActiveOrder"), vec!["Customer"]);
        assert!(!facts.references.iter().any(|r| is_prisma_scalar(&r.name)));
        assert!(
            !facts
                .definitions
                .iter()
                .any(|d| d.name == "db" || d.name == "client" || d.name == "Fake")
        );
    }

    #[test]
    fn malformed_idl_inputs_recover_without_panicking() {
        for (lang, bad) in [
            (IdlLanguage::Protobuf, "message Unclosed { /* unterminated"),
            (
                IdlLanguage::Protobuf,
                "service S { rpc Broken(\"unterminated",
            ),
            (
                IdlLanguage::GraphQl,
                "type Broken { \"\"\"unterminated block string",
            ),
            (
                IdlLanguage::GraphQl,
                "extend type Order implements Node\ntype Next { x: Order }",
            ),
            (
                IdlLanguage::Prisma,
                "model Unclosed { id Int /* unterminated",
            ),
        ] {
            let _ = parse(lang, bad);
        }
        // Brace-less `extend type Order implements Node` still parses `Next`.
        let facts = parse(
            IdlLanguage::GraphQl,
            "extend type Order implements Node\ntype Next { x: Order }",
        );
        assert_eq!(facts.definitions.len(), 1);
        assert_eq!(facts.definitions[0].name, "Next");
    }

    #[test]
    fn graphql_custom_schema_roots_executable_docs_and_escaped_block_strings() {
        let src = r#"
"""
Doc with escaped triple quotes \""" still inside comment: type Bogus { a: Int }
"""
type RootQuery {
  findOrder(filter: OrderFilter = { active: true }): Order
}

schema {
  query: RootQuery
  mutation: RootMutation
}

type RootMutation {
  archiveOrder(id: ID!): Order
}

fragment OrderFields on Order {
  id
  ...AuditFields
  ... on ExpressOrder {
    priority
  }
}

query GetOrders($filter: OrderFilter!) {
  findOrder(filter: $filter) {
    ...OrderFields
  }
}
"#;
        let facts = parse(IdlLanguage::GraphQl, src);
        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("RootQuery", "type"),
                ("RootQuery::findOrder", "query"),
                ("RootMutation", "type"),
                ("RootMutation::archiveOrder", "mutation"),
                ("OrderFields", "fragment"),
                ("GetOrders", "query"),
            ]
        );
        assert!(!facts.definitions.iter().any(|d| d.name == "Bogus"));

        let refs_of = |owner_path: &str| -> Vec<&str> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| r.name.as_str())
                .collect()
        };
        assert_eq!(
            refs_of("RootQuery::findOrder"),
            vec!["OrderFilter", "Order"]
        );
        assert_eq!(refs_of("RootMutation::archiveOrder"), vec!["Order"]);
        assert_eq!(
            refs_of("OrderFields"),
            vec!["Order", "AuditFields", "ExpressOrder"]
        );
        assert_eq!(refs_of("GetOrders"), vec!["OrderFilter", "OrderFields"]);
    }

    #[test]
    fn protobuf_handles_utf8_bom_extend_proto2_group_and_wkt_qualifier() {
        let src = "\u{feff}syntax = \"proto2\";\n\
// Unicode comment: 日本語テスト\n\
message Envelope {\n\
  optional google.protobuf.Timestamp created_at = 1;\n\
  repeated group Entry = 2 {\n\
    required Money amount = 3;\n\
  }\n\
}\n\
extend Envelope {\n\
  optional AuditInfo audit = 100;\n\
}\n";
        let facts = parse(IdlLanguage::Protobuf, src);
        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![("Envelope", "message"), ("Envelope::Entry", "message")]
        );
        let env_refs: Vec<(&str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.from == Some(0))
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        assert_eq!(env_refs, vec![("Timestamp", Some("google.protobuf"))]);
        let entry_refs: Vec<&str> = facts
            .references
            .iter()
            .filter(|r| r.from == Some(1))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(entry_refs, vec!["Money"]);
        let file_refs: Vec<&str> = facts
            .references
            .iter()
            .filter(|r| r.from.is_none())
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(file_refs, vec!["Envelope", "AuditInfo"]);
    }

    #[test]
    fn openapi_detection_accepts_valid_specs_and_rejects_normal_yaml_and_json() {
        // Positive cases: OpenAPI 3.0/3.1 YAML & JSON, Swagger 2.0 YAML & JSON.
        let oas3_yaml = "openapi: 3.0.3\ninfo:\n  title: Orders\npaths:\n  /orders:\n    get:\n      responses:\n        '200':\n          description: ok\n";
        let oas31_yaml =
            "---\n'openapi': \"3.1.0\"\ncomponents:\n  schemas:\n    Order:\n      type: object\n";
        let swagger2_json = r#"{"swagger": "2.0", "basePath": "/api/v1", "paths": {}, "definitions": {"Order": {"type": "object"}}}"#;
        let oas3_json_reordered = "\u{feff}{\n  \"paths\": {},\n  \"openapi\": \"3.0.1\"\n}\n";

        assert!(is_openapi_file("api/openapi.yaml", oas3_yaml));
        assert!(is_openapi_file("api/SPEC.YML", oas31_yaml));
        assert!(is_openapi_file("api/swagger.json", swagger2_json));
        assert!(is_openapi_file("api/spec.json", oas3_json_reordered));
        assert_eq!(
            IdlLanguage::detect("api/openapi.yaml", oas3_yaml),
            Some(IdlLanguage::OpenApi)
        );
        // Extension-only `for_file` MUST NOT claim ordinary YAML/JSON files.
        assert_eq!(IdlLanguage::for_file("api/openapi.yaml"), None);
        assert_eq!(IdlLanguage::for_file("api/swagger.json"), None);
        // Wrong extension with OpenAPI text must not match.
        assert!(!is_openapi_file("docs/openapi.md", oas3_yaml));
        assert!(!is_openapi_file("src/spec.txt", swagger2_json));

        // Strict negative cases: normal config/CI/container/K8s files.
        let package_json = r#"{
  "name": "web-app",
  "version": "1.0.0",
  "dependencies": {
    "openapi": "3.0.0",
    "swagger": "2.0.0"
  }
}"#;
        let tsconfig_json = r#"{
  // TypeScript config mentioning openapi 3.0
  "compilerOptions": {
    "paths": { "@/*": ["src/*"] }
  }
}"#;
        let github_ci = "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo 'openapi: 3.0.0'\n";
        let docker_compose =
            "version: '3.8'\nservices:\n  api:\n    image: swaggerapi/swagger-ui\n";
        let k8s_crd = concat!(
            "apiVersion: apiextensions.k8s.io/v1\n",
            "kind: CustomResourceDefinition\n",
            "metadata:\n",
            "  name: orders.acme.io\n",
            "spec:\n",
            "  versions:\n",
            "    - name: v1\n",
            "      schema:\n",
            "        openAPIV3Schema:\n",
            "          type: object\n",
        );
        let no_structure_yaml = "openapi: 3.0.3\ninfo:\n  title: Incomplete\n";
        let bad_version_yaml = "openapi: 2.0\npaths:\n  /a:\n    get: {}\n";
        let bad_swagger_ver = "swagger: 3.0\npaths:\n  /a:\n    get: {}\n";
        let multi_doc_split = "---\nopenapi: 3.0.3\n---\npaths:\n  /a:\n    get: {}\n";
        let scalar_paths_json = r#"{"openapi": "3.0.3", "paths": "not-an-object"}"#;

        for (file, content) in [
            ("package.json", package_json),
            ("tsconfig.json", tsconfig_json),
            (".github/workflows/ci.yml", github_ci),
            ("docker-compose.yml", docker_compose),
            ("k8s/crd.yaml", k8s_crd),
            ("api/partial.yaml", no_structure_yaml),
            ("api/badver.yaml", bad_version_yaml),
            ("api/badswag.yaml", bad_swagger_ver),
            ("api/multidoc.yaml", multi_doc_split),
            ("api/scalar.json", scalar_paths_json),
        ] {
            assert!(
                !is_openapi_file(file, content),
                "{file} must NOT be detected as OpenAPI"
            );
            assert_eq!(IdlLanguage::detect(file, content), None, "{file}");
        }
    }

    #[test]
    fn parses_openapi3_yaml_operations_servers_schemas_refs_and_spans() {
        let src = "\
openapi: 3.0.3
info:
  title: Orders API
  version: 1.0.0
servers:
  - url: https://api.example.com/api/v1
    description: Production
  - url: https://staging.example.com/staging
paths:
  /orders/{id}:
    # Fetch a single order
    get:
      summary: |
        Returns one order.
        Fake example: $ref: '#/components/schemas/FakeInBlock'
      operationId: getOrder # inline comment
      responses:
        '200':
          description: OK
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/Order'
    delete: { responses: { '204': { description: Deleted } } }
  '/orders':
    post:
      requestBody:
        $ref: '#/components/requestBodies/CreateOrderBody'
      responses:
        '201':
          content:
            application/json:
              schema: { $ref: '#/components/schemas/Order' }
components:
  requestBodies:
    CreateOrderBody:
      content:
        application/json:
          schema:
            $ref: '#/components/schemas/CreateOrderRequest'
  schemas:
    Order:
      type: object
      properties:
        id:
          type: string
        total:
          $ref: './common.yaml#/components/schemas/Money'
    CreateOrderRequest:
      type: object
      allOf:
        - $ref: './common.yaml#/components/schemas/Money'
";
        let facts = parse(IdlLanguage::OpenApi, src);
        assert_eq!(facts.language, IdlLanguage::OpenApi);

        let defs: Vec<(&str, &str, usize, usize)> = facts
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d.kind.as_str(), d.start, d.end))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("getOrder", "endpoint", 12, 23),
                ("DELETE /api/v1/orders/{id}", "endpoint", 24, 24),
                ("POST /api/v1/orders", "endpoint", 26, 33),
                ("Order", "schema", 42, 48),
                ("CreateOrderRequest", "schema", 49, 52),
            ]
        );

        let routes: Vec<(Option<HttpMethod>, &str, &str)> = facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            routes,
            vec![
                (Some(HttpMethod::Get), "/api/v1/orders/:param", "getOrder"),
                (
                    Some(HttpMethod::Delete),
                    "/api/v1/orders/:param",
                    "DELETE /api/v1/orders/{id}"
                ),
                (
                    Some(HttpMethod::Post),
                    "/api/v1/orders",
                    "POST /api/v1/orders"
                ),
            ]
        );

        let refs_of = |owner_name: &str| -> Vec<(&str, Option<&str>, usize)> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.name == owner_name)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref(), r.line))
                .collect()
        };

        assert_eq!(refs_of("getOrder"), vec![("Order", None, 23)]);
        assert_eq!(
            refs_of("POST /api/v1/orders"),
            vec![("CreateOrderRequest", None, 28), ("Order", None, 33)]
        );
        assert_eq!(refs_of("Order"), vec![("Money", Some("./common.yaml"), 48)]);
        assert_eq!(
            refs_of("CreateOrderRequest"),
            vec![("Money", Some("./common.yaml"), 52)]
        );
        // External import deduplicated once per referenced file.
        assert_eq!(facts.imports.len(), 1);
        assert_eq!(facts.imports[0].path, "./common.yaml");
        assert_eq!(facts.imports[0].line, 48);
        // Block-scalar decoy must never appear.
        assert!(!facts.references.iter().any(|r| r.name == "FakeInBlock"));
    }

    #[test]
    fn parses_swagger2_json_basepath_operations_definitions_and_exact_lines() {
        let src = r##"{
  "swagger": "2.0",
  "basePath": "/api/v2",
  "paths": {
    "/orders/{orderId}": {
      "get": {
        "operationId": "getOrderV2",
        "responses": {
          "200": {
            "schema": { "$ref": "#/definitions/Order" }
          }
        }
      },
      "patch": {
        "parameters": [
          {
            "in": "body",
            "schema": { "$ref": "./common.json#/definitions/PatchPayload" }
          }
        ]
      }
    }
  },
  "definitions": {
    "Order": {
      "type": "object",
      "properties": {
        "total": { "$ref": "./common.json#/definitions/Money" },
        "customer": { "$ref": "#/definitions/Customer" }
      }
    },
    "Customer": {
      "type": "object"
    }
  }
}
"##;
        assert!(is_openapi_file("api/swagger.json", src));
        let facts = parse(IdlLanguage::OpenApi, src);

        let defs: Vec<(&str, &str, usize, usize)> = facts
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d.kind.as_str(), d.start, d.end))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("getOrderV2", "endpoint", 6, 13),
                ("PATCH /api/v2/orders/{orderId}", "endpoint", 14, 21),
                ("Order", "schema", 25, 31),
                ("Customer", "schema", 32, 34),
            ]
        );

        let routes: Vec<(Option<HttpMethod>, &str)> = facts
            .routes
            .iter()
            .map(|r| (r.method, r.path.as_str()))
            .collect();
        assert_eq!(
            routes,
            vec![
                (Some(HttpMethod::Get), "/api/v2/orders/:param"),
                (Some(HttpMethod::Patch), "/api/v2/orders/:param"),
            ]
        );

        let refs_of = |owner_name: &str| -> Vec<(&str, Option<&str>, usize)> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.name == owner_name)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref(), r.line))
                .collect()
        };

        assert_eq!(refs_of("getOrderV2"), vec![("Order", None, 10)]);
        assert_eq!(
            refs_of("PATCH /api/v2/orders/{orderId}"),
            vec![("PatchPayload", Some("./common.json"), 18)]
        );
        assert_eq!(
            refs_of("Order"),
            vec![("Money", Some("./common.json"), 28), ("Customer", None, 29),]
        );
        assert_eq!(facts.imports.len(), 1);
        assert_eq!(facts.imports[0].path, "./common.json");
    }

    #[test]
    fn openapi_extracts_server_base_paths_and_rejects_unsafe_refs() {
        assert_eq!(
            extract_server_base_path("/api/v1").as_deref(),
            Some("/api/v1")
        );
        assert_eq!(
            extract_server_base_path("/api/v1/").as_deref(),
            Some("/api/v1")
        );
        assert_eq!(extract_server_base_path("/"), None);
        assert_eq!(
            extract_server_base_path("https://api.example.com/api/v1").as_deref(),
            Some("/api/v1")
        );
        assert_eq!(
            extract_server_base_path("https://{env}.example.com/v2/").as_deref(),
            Some("/v2")
        );
        assert_eq!(extract_server_base_path("https://api.example.com"), None);
        assert_eq!(extract_server_base_path("https://api.example.com/"), None);

        // Remote URLs and absolute paths must be ignored by `parse_openapi_ref`.
        assert!(
            parse_openapi_ref("https://example.com/common.yaml#/components/schemas/Money")
                .is_none()
        );
        assert!(parse_openapi_ref("/etc/passwd#/components/schemas/Secret").is_none());
        assert!(parse_openapi_ref("C:\\Windows\\secret.yaml#/components/schemas/Secret").is_none());

        // Malformed OpenAPI YAML and JSON never panic.
        let _ = parse(
            IdlLanguage::OpenApi,
            "{\"openapi\": \"3.0.3\", \"paths\": {\"/a\": {\"get\": {",
        );
        let _ = parse(
            IdlLanguage::OpenApi,
            "openapi: 3.0.3\npaths:\n  /a:\n    get:\n      operationId: \"unclosed",
        );
    }

    #[test]
    fn openapi_31_webhooks_and_reusable_path_items_link_operations_to_schemas() {
        let yaml = "\
openapi: 3.1.0
info:
  title: Orders
  version: 1.0.0
paths:
  /orders:
    get:
      operationId: listOrders
webhooks:
  orderCreated:
    post:
      requestBody:
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/Order'
  $comment: not a webhook
components:
  schemas:
    Order:
      type: object
";
        let facts = parse(IdlLanguage::OpenApi, yaml);
        let names: Vec<&str> = facts.definitions.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["listOrders", "POST orderCreated", "Order"]);
        let webhook = names
            .iter()
            .position(|n| *n == "POST orderCreated")
            .unwrap();
        assert!(
            facts
                .references
                .iter()
                .any(|r| r.name == "Order" && r.from == Some(webhook)),
            "webhook payload must reference its schema: {:?}",
            facts.references
        );
        // Event-named webhooks are not HTTP routes; only `paths:` entries are.
        let routes: Vec<&str> = facts.routes.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(routes, vec!["/orders"]);

        let json = r##"{
  "openapi": "3.1.0",
  "info": {"title": "Items", "version": "1"},
  "paths": {"/items": {"$ref": "#/components/pathItems/ItemOps"}},
  "webhooks": {
    "itemDeleted": {"post": {"operationId": "onItemDeleted",
      "requestBody": {"$ref": "#/components/requestBodies/ItemBody"}}}
  },
  "components": {
    "pathItems": {
      "ItemOps": {"get": {"responses": {"200": {"content": {"application/json":
        {"schema": {"$ref": "#/components/schemas/Item"}}}}}}}
    },
    "requestBodies": {"ItemBody": {"content": {"application/json":
      {"schema": {"$ref": "#/components/schemas/Item"}}}}},
    "schemas": {"Item": {"type": "object"}}
  }
}"##;
        let facts = parse(IdlLanguage::OpenApi, json);
        let names: Vec<&str> = facts.definitions.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"onItemDeleted"), "{names:?}");
        assert!(names.contains(&"GET /items"), "{names:?}");
        assert!(names.contains(&"Item"), "{names:?}");
        for owner in ["onItemDeleted", "GET /items"] {
            let id = names.iter().position(|n| *n == owner).unwrap();
            assert!(
                facts
                    .references
                    .iter()
                    .any(|r| r.name == "Item" && r.from == Some(id)),
                "{owner} must reach Item: {:?}",
                facts.references
            );
        }
    }

    #[test]
    fn asyncapi_detection_accepts_valid_2x_3x_specs_and_rejects_normal_yaml_json_and_openapi() {
        let async2_yaml = "asyncapi: 2.6.0\ninfo:\n  title: Orders\nchannels:\n  orders.created:\n    publish:\n      operationId: publishOrder\n";
        let async3_yaml =
            "---\n'asyncapi': \"3.0.0\"\noperations:\n  sendOrder:\n    action: send\n";
        let async2_components_only =
            "asyncapi: 2.0.0\ncomponents:\n  schemas:\n    Money:\n      type: object\n";
        let async3_json_bom = "\u{feff}{\n  \"channels\": {},\n  \"asyncapi\": \"3.1.0\"\n}\n";

        assert!(is_asyncapi_file("events/orders.yaml", async2_yaml));
        assert!(is_asyncapi_file("events/SPEC.YML", async3_yaml));
        assert!(is_asyncapi_file(
            "events/common.yaml",
            async2_components_only
        ));
        assert!(is_asyncapi_file("events/users.json", async3_json_bom));
        assert_eq!(
            IdlLanguage::detect("events/orders.yaml", async2_yaml),
            Some(IdlLanguage::AsyncApi)
        );
        assert_eq!(
            IdlLanguage::detect("events/users.json", async3_json_bom),
            Some(IdlLanguage::AsyncApi)
        );
        assert_eq!(IdlLanguage::AsyncApi.name(), "AsyncAPI");
        // Extension-only `for_file` MUST NOT claim ordinary YAML/JSON files.
        assert_eq!(IdlLanguage::for_file("events/orders.yaml"), None);
        assert_eq!(IdlLanguage::for_file("events/users.json"), None);
        // Wrong extension must not match.
        assert!(!is_asyncapi_file("docs/asyncapi.md", async2_yaml));
        assert!(!is_asyncapi_file("notes/events.txt", async3_json_bom));

        // OpenAPI / Swagger specs MUST NEVER be misclassified as AsyncAPI.
        let oas3_yaml = "openapi: 3.0.3\npaths:\n  /orders:\n    get: {}\ncomponents:\n  schemas:\n    Order:\n      type: object\n";
        let swagger2_json = r#"{"swagger": "2.0", "paths": {}, "definitions": {}}"#;
        assert!(!is_asyncapi_file("api/openapi.yaml", oas3_yaml));
        assert!(!is_asyncapi_file("api/swagger.json", swagger2_json));
        assert_eq!(
            IdlLanguage::detect("api/openapi.yaml", oas3_yaml),
            Some(IdlLanguage::OpenApi)
        );
        assert_eq!(
            IdlLanguage::detect("api/swagger.json", swagger2_json),
            Some(IdlLanguage::OpenApi)
        );

        // Strict negative cases: normal YAML/JSON/CI/K8s/Docker/incomplete/bad-version files.
        let package_json = r#"{
  "name": "event-app",
  "version": "1.0.0",
  "dependencies": {
    "asyncapi": "3.0.0"
  },
  "channels": { "x": {} }
}"#;
        let tsconfig_json =
            "{\n  // asyncapi: 3.0.0\n  \"compilerOptions\": { \"strict\": true }\n}\n";
        let github_ci = "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo 'asyncapi: 2.6.0'\n";
        let docker_compose = "version: '3.8'\nservices:\n  broker:\n    image: asyncapi/cli\n";
        let k8s_yaml =
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: asyncapi-worker\n";
        let no_structure = "asyncapi: 2.6.0\ninfo:\n  title: Stub\n";
        let bad_ver_1 = "asyncapi: 1.2.0\nchannels:\n  a: {}\n";
        let bad_ver_4 = "asyncapi: 4.0.0\nchannels:\n  a: {}\n";
        let indented_asyncapi = "nested:\n  asyncapi: 2.6.0\nchannels:\n  a: {}\n";
        let multi_doc_split = "---\nasyncapi: 2.6.0\n---\nchannels:\n  a: {}\n";
        let scalar_channels_json = r#"{"asyncapi": "3.0.0", "channels": "not-an-object"}"#;

        for (file, content) in [
            ("package.json", package_json),
            ("tsconfig.json", tsconfig_json),
            (".github/workflows/ci.yml", github_ci),
            ("docker-compose.yml", docker_compose),
            ("k8s/deploy.yaml", k8s_yaml),
            ("events/stub.yaml", no_structure),
            ("events/v1.yaml", bad_ver_1),
            ("events/v4.yaml", bad_ver_4),
            ("events/indented.yaml", indented_asyncapi),
            ("events/multidoc.yaml", multi_doc_split),
            ("events/scalar.json", scalar_channels_json),
        ] {
            assert!(
                !is_asyncapi_file(file, content),
                "{file} must NOT be detected as AsyncAPI"
            );
            assert_eq!(IdlLanguage::detect(file, content), None, "{file}");
        }
    }

    #[test]
    fn parses_asyncapi2_yaml_channels_operations_messages_schemas_refs_and_spans() {
        let src = "\
asyncapi: 2.6.0
info:
  title: Orders Events
  version: 1.0.0
channels:
  orders.created:
    description: |
      Emitted when an order is created.
      Decoy: $ref: '#/components/schemas/FakeInBlock'
    publish:
      operationId: publishOrderCreated # inline comment
      message:
        $ref: '#/components/messages/OrderCreated'
    subscribe:
      operationId: onOrderCreated
      message:
        oneOf:
          - $ref: '#/components/messages/OrderCreated'
          - $ref: './common.yaml#/components/messages/AuditEvent'
  user/signedup:
    subscribe:
      message:
        payload:
          $ref: '#/components/schemas/UserSignedUpPayload'
  billing/{tenant}/invoices:
    parameters:
      tenant:
        $ref: '#/components/parameters/TenantParam'
    publish: { operationId: publishInvoice, message: { $ref: '#/components/messages/InvoiceMsg' } }
components:
  parameters:
    TenantParam:
      schema:
        $ref: '#/components/schemas/TenantId'
  messageTraits:
    LoopA:
      $ref: '#/components/messageTraits/LoopB'
    LoopB:
      $ref: '#/components/messageTraits/LoopA'
  messages:
    OrderCreated:
      traits:
        - $ref: '#/components/messageTraits/LoopA'
      payload:
        $ref: '#/components/schemas/OrderCreated'
    InvoiceMsg:
      payload:
        $ref: './common.yaml#/components/schemas/Money'
  schemas:
    OrderCreated:
      type: object
      properties:
        total:
          $ref: './common.yaml#/components/schemas/Money'
    UserSignedUpPayload:
      type: object
    TenantId:
      type: string
";
        let facts = parse(IdlLanguage::AsyncApi, src);
        assert_eq!(facts.language, IdlLanguage::AsyncApi);

        let defs: Vec<(&str, &str, usize, usize)> = facts
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d.kind.as_str(), d.start, d.end))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("orders.created", "channel", 6, 19),
                ("user/signedup", "channel", 20, 24),
                ("billing/{tenant}/invoices", "channel", 25, 29),
                ("publishOrderCreated", "operation", 10, 13),
                ("onOrderCreated", "operation", 14, 19),
                ("subscribe user/signedup", "operation", 21, 24),
                ("publishInvoice", "operation", 29, 29),
                ("OrderCreated", "message", 41, 45),
                ("InvoiceMsg", "message", 46, 48),
                ("OrderCreated", "schema", 50, 54),
                ("UserSignedUpPayload", "schema", 55, 56),
                ("TenantId", "schema", 57, 58),
            ]
        );

        let def_idx = |name: &str, kind: &str| -> usize {
            facts
                .definitions
                .iter()
                .position(|d| d.name == name && d.kind == kind)
                .unwrap_or_else(|| panic!("missing {kind} {name}"))
        };
        let refs_of = |owner_idx: usize| -> Vec<(&str, Option<&str>, Option<usize>, usize)> {
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(owner_idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref(), r.target, r.line))
                .collect()
        };

        let ch_orders = def_idx("orders.created", "channel");
        let ch_billing = def_idx("billing/{tenant}/invoices", "channel");
        let op_pub = def_idx("publishOrderCreated", "operation");
        let op_sub = def_idx("onOrderCreated", "operation");
        let op_user = def_idx("subscribe user/signedup", "operation");
        let msg_order = def_idx("OrderCreated", "message");
        let schema_order = def_idx("OrderCreated", "schema");
        let schema_user = def_idx("UserSignedUpPayload", "schema");
        let schema_tenant = def_idx("TenantId", "schema");

        // Channel-level parameter alias resolves transitively to TenantId schema.
        assert_eq!(
            refs_of(ch_billing),
            vec![("TenantId", None, Some(schema_tenant), 28)]
        );
        // 2.x publish op links both to enclosing channel and to its message target.
        assert_eq!(
            refs_of(op_pub),
            vec![
                ("orders.created", None, Some(ch_orders), 10),
                ("OrderCreated", None, Some(msg_order), 13),
            ]
        );
        // 2.x subscribe op links to channel, internal message, and external message.
        assert_eq!(
            refs_of(op_sub),
            vec![
                ("orders.created", None, Some(ch_orders), 14),
                ("OrderCreated", None, Some(msg_order), 18),
                ("AuditEvent", Some("./common.yaml#message"), None, 19),
            ]
        );
        // Fallback operation name links to channel and inline payload schema.
        assert_eq!(
            refs_of(op_user),
            vec![
                (
                    "user/signedup",
                    None,
                    Some(def_idx("user/signedup", "channel")),
                    21
                ),
                ("UserSignedUpPayload", None, Some(schema_user), 24),
            ]
        );
        // Same-name message `OrderCreated` resolves cleanly to schema `OrderCreated` (and survives LoopA<->LoopB cycle!).
        assert_eq!(
            refs_of(msg_order),
            vec![("OrderCreated", None, Some(schema_order), 45)]
        );
        assert_eq!(
            refs_of(schema_order),
            vec![("Money", Some("./common.yaml#schema"), None, 54)]
        );
        // External import deduplicated once.
        assert_eq!(facts.imports.len(), 1);
        assert_eq!(facts.imports[0].path, "./common.yaml");
        // Block-scalar decoy must never appear.
        assert!(!facts.references.iter().any(|r| r.name == "FakeInBlock"));
        // Unsafe external refs are rejected.
        assert!(parse_asyncapi_ref("https://example.com/a.yaml#/components/schemas/X").is_none());
        assert!(parse_asyncapi_ref("/etc/passwd#/components/schemas/X").is_none());
        assert!(parse_asyncapi_ref("C:\\Windows\\a.yaml#/components/schemas/X").is_none());
    }

    #[test]
    fn parses_asyncapi3_json_channels_addresses_operations_components_and_refs() {
        let src = r##"{
  "asyncapi": "3.0.0",
  "info": { "title": "Billing Events", "version": "1.0.0" },
  "channels": {
    "userSignedup": {
      "address": "user/signedup",
      "messages": {
        "userSignedUp": { "$ref": "#/components/messages/UserSignedUp" }
      }
    },
    "billingInvoices": {
      "address": "billing/{tenant}/invoices",
      "messages": {
        "invoiceIssued": {
          "payload": { "$ref": "#/components/schemas/InvoiceIssued" }
        }
      }
    },
    "orders.created": {
      "address": "orders.created"
    }
  },
  "operations": {
    "sendUserSignedup": {
      "action": "send",
      "channel": { "$ref": "#/channels/userSignedup" },
      "messages": [
        { "$ref": "#/channels/userSignedup/messages/userSignedUp" }
      ]
    },
    "receiveInvoiceIssued": {
      "action": "receive",
      "channel": { "$ref": "#/channels/billingInvoices" },
      "messages": [
        { "$ref": "#/channels/billingInvoices/messages/invoiceIssued" }
      ],
      "reply": {
        "channel": { "$ref": "#/components/channels/invoiceReplies" },
        "messages": [
          { "$ref": "#/components/messages/InvoiceAck" }
        ]
      }
    }
  },
  "components": {
    "channels": {
      "invoiceReplies": {
        "address": "billing/replies"
      }
    },
    "messages": {
      "UserSignedUp": {
        "payload": { "$ref": "#/components/schemas/UserSignedUpPayload" }
      },
      "InvoiceAck": {
        "payload": { "$ref": "./common.yaml#/components/schemas/AckPayload" }
      }
    },
    "schemas": {
      "UserSignedUpPayload": {
        "type": "object",
        "properties": {
          "total": { "$ref": "./common.yaml#/components/schemas/Money" }
        }
      },
      "InvoiceIssued": {
        "type": "object",
        "properties": {
          "next": { "$ref": "#/components/schemas/CyclePeer" }
        }
      },
      "CyclePeer": {
        "type": "object",
        "properties": {
          "prev": { "$ref": "#/components/schemas/InvoiceIssued" }
        }
      }
    }
  }
}
"##;
        assert!(is_asyncapi_file("events/billing.json", src));
        let facts = parse(IdlLanguage::AsyncApi, src);

        let defs: Vec<(&str, &str, usize, usize)> = facts
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d.kind.as_str(), d.start, d.end))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("userSignedup", "channel", 5, 10),
                ("billingInvoices", "channel", 11, 18),
                ("orders.created", "channel", 19, 21),
                ("invoiceReplies", "channel", 47, 49),
                ("sendUserSignedup", "operation", 24, 30),
                ("receiveInvoiceIssued", "operation", 31, 43),
                ("UserSignedUp", "message", 52, 54),
                ("InvoiceAck", "message", 55, 57),
                ("UserSignedUpPayload", "schema", 60, 65),
                ("InvoiceIssued", "schema", 66, 71),
                ("CyclePeer", "schema", 72, 77),
            ]
        );

        // Channel addresses recorded only where `address != key`.
        assert_eq!(
            facts.channel_addresses,
            vec![
                (0, "user/signedup".to_owned()),
                (1, "billing/{tenant}/invoices".to_owned()),
                (3, "billing/replies".to_owned()),
            ]
        );

        let refs_of = |owner_name: &str| -> Vec<(&str, Option<&str>, Option<usize>)> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.name == owner_name)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref(), r.target))
                .collect()
        };

        // 3.0 operations resolve `#/channels/<ch>` AND `#/channels/<ch>/messages/<msg>`!
        assert_eq!(
            refs_of("sendUserSignedup"),
            vec![
                ("userSignedup", None, Some(0)),
                ("UserSignedUp", None, Some(6)),
            ]
        );
        assert_eq!(
            refs_of("receiveInvoiceIssued"),
            vec![
                ("billingInvoices", None, Some(1)),
                ("InvoiceIssued", None, Some(9)),
                ("invoiceReplies", None, Some(3)),
                ("InvoiceAck", None, Some(7)),
            ]
        );
        // Circular schema `$ref`s preserved cleanly without infinite loops.
        assert_eq!(
            refs_of("InvoiceIssued"),
            vec![("CyclePeer", None, Some(10))]
        );
        assert_eq!(refs_of("CyclePeer"), vec![("InvoiceIssued", None, Some(9))]);
        assert_eq!(
            refs_of("UserSignedUpPayload"),
            vec![("Money", Some("./common.yaml#schema"), None)]
        );
        assert_eq!(facts.imports.len(), 1);
        assert_eq!(facts.imports[0].path, "./common.yaml");

        // Malformed AsyncAPI YAML and JSON never panic.
        let _ = parse(
            IdlLanguage::AsyncApi,
            "{\"asyncapi\": \"3.0.0\", \"channels\": {\"a\": {",
        );
        let _ = parse(
            IdlLanguage::AsyncApi,
            "asyncapi: 2.6.0\nchannels:\n  orders.created:\n    publish:\n      operationId: \"unclosed",
        );
    }

    #[test]
    fn protobuf_oneof_stream_rpcs_and_import_public_weak_depth() {
        let src = r#"
syntax = "proto3";
package acme.events.v1;

import public "common/envelope.proto";
import weak "common/optional_meta.proto";

service StreamService {
  rpc ClientStream(stream .common.Chunk) returns (UploadReceipt);
  rpc ServerStream(WatchFilter) returns (stream common.EventItem);
  rpc BidiStream(stream BidiReq) returns (stream BidiResp);
  rpc NamedStreamMsg(stream) returns (UploadReceipt);
}

message EventEnvelope {
  oneof payload {
    option (acme.required) = true;
    .common.OrderCreated created = 1 [deprecated = true];
    common.OrderCancelled cancelled = 2;
    string raw_text = 3;
  }
  message Nested {
    oneof detail {
      AuditMeta meta = 1;
    }
  }
}
"#;
        let facts = parse(IdlLanguage::Protobuf, src);
        let imports: Vec<(&str, bool)> = facts
            .imports
            .iter()
            .map(|i| (i.path.as_str(), i.reexport))
            .collect();
        assert_eq!(
            imports,
            vec![
                ("common/envelope.proto", true),
                ("common/optional_meta.proto", false),
            ]
        );

        let refs_of = |owner_path: &str| -> Vec<(&str, Option<&str>)> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
                .collect()
        };

        assert_eq!(
            refs_of("StreamService::ClientStream"),
            vec![("Chunk", Some("common")), ("UploadReceipt", None)]
        );
        assert_eq!(
            refs_of("StreamService::ServerStream"),
            vec![("WatchFilter", None), ("EventItem", Some("common"))]
        );
        assert_eq!(
            refs_of("StreamService::BidiStream"),
            vec![("BidiReq", None), ("BidiResp", None)]
        );
        assert_eq!(
            refs_of("StreamService::NamedStreamMsg"),
            vec![("stream", None), ("UploadReceipt", None)]
        );
        assert_eq!(
            refs_of("EventEnvelope"),
            vec![
                ("OrderCreated", Some("common")),
                ("OrderCancelled", Some("common")),
            ]
        );
        assert_eq!(refs_of("EventEnvelope::Nested"), vec![("AuditMeta", None)]);
    }

    #[test]
    fn graphql_federation_extend_types_interfaces_inputs_and_directives() {
        let src = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@external", "@requires", "@provides", "@shareable"])

directive @auth(requires: Role = USER) on FIELD_DEFINITION | OBJECT

type Order @key(fields: "id") @key(fields: "sku") {
  id: ID!
  total: Money!
}

extend type Order @shareable {
  shipment: Shipment! @provides(fields: "trackingCode")
}

extend type User @key(fields: "id") {
  id: ID! @external
  orders(filter: OrderFilter): [Order!]! @requires(fields: "id")
}

extend type Query @shareable {
  orderById(id: ID!): Order
}

extend type Mutation {
  cancelOrder(input: CancelOrderInput!): Order!
}

extend interface Node @key(fields: "id") {
  id: ID! @external
  audit: AuditInfo!
}

extend input OrderFilter @tag(name: "v2") {
  currency: CurrencyCode @inaccessible
}
"#;
        let facts = parse(IdlLanguage::GraphQl, src);
        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.kind.as_str()))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("Order", "type"),
                ("Query::orderById", "query"),
                ("Mutation::cancelOrder", "mutation"),
            ]
        );

        let refs_of = |owner_path: &str| -> Vec<&str> {
            let idx = facts
                .definitions
                .iter()
                .position(|d| d.path == owner_path)
                .expect("owner exists");
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| r.name.as_str())
                .collect()
        };

        // Same-file `extend type Order` attaches `Shipment` directly to `Order` without self-ref.
        assert_eq!(refs_of("Order"), vec!["Money", "Shipment"]);
        assert_eq!(refs_of("Query::orderById"), vec!["Order"]);
        assert_eq!(
            refs_of("Mutation::cancelOrder"),
            vec!["CancelOrderInput", "Order"]
        );

        // Cross-file `extend type User`, `extend interface Node`, and `extend input OrderFilter`
        // preserve both header refs and qualifier-tagged body field refs!
        let file_refs: Vec<(&str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.from.is_none())
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        assert_eq!(
            file_refs,
            vec![
                ("Role", None),
                ("User", None),
                ("OrderFilter", Some("User")),
                ("Order", Some("User")),
                ("Query", None),
                ("Mutation", None),
                ("Node", None),
                ("AuditInfo", Some("Node")),
                ("OrderFilter", None),
                ("CurrencyCode", Some("OrderFilter")),
            ]
        );
    }

    #[test]
    fn proto_deeply_nested_messages_do_not_overflow_stack() {
        let deep_unclosed = "message M { ".repeat(5000);
        let facts = parse(IdlLanguage::Protobuf, &deep_unclosed);
        assert_eq!(facts.definitions.len(), MAX_PROTO_DEPTH + 1);
        for def in &facts.definitions {
            assert!(def.bytes.start <= def.bytes.end && def.bytes.end <= deep_unclosed.len());
        }

        let mut deep_balanced = String::new();
        for i in 0..120 {
            deep_balanced.push_str(&format!("message M{i} {{\n"));
        }
        deep_balanced.push_str("  int32 x = 1;\n");
        for _ in 0..120 {
            deep_balanced.push_str("}\n");
        }
        deep_balanced.push_str("message Tail { string id = 1; }\n");
        let balanced = parse(IdlLanguage::Protobuf, &deep_balanced);
        assert!(
            balanced.definitions.iter().any(|d| d.name == "Tail"),
            "messages after a deep block must still be parsed: {:?}",
            balanced.definitions
        );
    }

    #[test]
    fn openapi_31_yaml_components_path_items_and_path_and_webhook_refs() {
        let yaml = "\
openapi: 3.1.0
info:
  title: Orders
  version: 1.0.0
paths:
  /items:
    $ref: '#/components/pathItems/ItemOps'
  /alias-only:
    $ref: '#/components/pathItems/AliasOnly'
webhooks:
  itemShipped:
    $ref: '#/components/pathItems/ShippedWebhook'
  itemFlow: { $ref: '#/components/pathItems/FlowWebhook' }
components:
  pathItems:
    ItemOps:
      parameters:
        - $ref: '#/components/parameters/TenantHeader'
      get:
        description: |
          Lists items for the tenant.
        responses:
          '200':
            content:
              application/json:
                schema:
                  $ref: '#/components/schemas/Item'
      post:
        operationId: createItem
        requestBody:
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/NewItem'
    ShippedWebhook:
      post:
        operationId: onItemShipped
        requestBody:
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/Item'
    FlowWebhook:
      post:
        requestBody:
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/Item'
    AliasOnly:
      $ref: '#/components/schemas/AliasTarget'
  parameters:
    TenantHeader:
      schema:
        $ref: '#/components/schemas/TenantId'
  schemas:
    Item:
      type: object
    NewItem:
      type: object
    TenantId:
      type: string
    AliasTarget:
      type: object
";
        let facts = parse(IdlLanguage::OpenApi, yaml);
        let names: Vec<&str> = facts.definitions.iter().map(|d| d.name.as_str()).collect();
        for expected in [
            "GET /items",
            "createItem",
            "onItemShipped",
            "POST itemFlow",
            "Item",
            "NewItem",
            "TenantId",
            "AliasTarget",
        ] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
        }

        let refs_of = |owner: &str| -> Vec<&str> {
            let idx = names.iter().position(|n| *n == owner).unwrap();
            facts
                .references
                .iter()
                .filter(|r| r.from == Some(idx))
                .map(|r| r.name.as_str())
                .collect()
        };
        assert!(refs_of("GET /items").contains(&"Item"));
        assert!(refs_of("GET /items").contains(&"TenantId"));
        assert!(refs_of("createItem").contains(&"NewItem"));
        assert!(refs_of("createItem").contains(&"TenantId"));
        assert!(refs_of("onItemShipped").contains(&"Item"));
        assert!(refs_of("POST itemFlow").contains(&"Item"));

        // `AliasOnly` has no inline HTTP methods, so its `$ref` falls back to `component_aliases`
        // and reaches `AliasTarget` at file scope.
        assert!(
            facts
                .references
                .iter()
                .any(|r| r.from.is_none() && r.name == "AliasTarget"),
            "expected AliasOnly fallback ref to AliasTarget: {:?}",
            facts.references
        );

        // Byte spans for `GET /items` include its block-scalar description and schema ref.
        let get_def = facts
            .definitions
            .iter()
            .find(|d| d.name == "GET /items")
            .unwrap();
        let get_src = &yaml[get_def.bytes.clone()];
        assert!(get_src.starts_with("get:"), "{get_src}");
        assert!(get_src.contains("Lists items for the tenant."), "{get_src}");
        assert!(get_src.contains("#/components/schemas/Item"), "{get_src}");

        // HTTP routes bind `/items` to both `GET` and `POST`, while event-named webhooks do not.
        let route_pairs: Vec<(Option<HttpMethod>, &str)> = facts
            .routes
            .iter()
            .map(|r| (r.method, r.path.as_str()))
            .collect();
        assert_eq!(
            route_pairs,
            vec![
                (Some(HttpMethod::Get), "/items"),
                (Some(HttpMethod::Post), "/items"),
            ]
        );
    }
}
