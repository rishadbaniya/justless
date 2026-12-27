//! Zero-dependency code-graph fact extractors for IDL schema languages:
//! Protobuf (`.proto`), GraphQL (`.graphql`, `.gql`), and Prisma (`.prisma`).
//!
//! Produces the same [`Definition`], [`Reference`], and [`Import`] records as
//! [`crate::polyglot`] without Tree-sitter or any external parser crate, so IDL
//! schemas stay indexed even under `--no-default-features`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::polyglot::{Definition, Import, Reference};
use crate::rust_syntax::Kind;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize)]
pub enum IdlLanguage {
    Protobuf,
    GraphQl,
    Prisma,
}

impl IdlLanguage {
    /// Detects an IDL schema language from a file path's extension.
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

    /// Display name used in `map`, `lookup --graph`, and cross-area summaries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Protobuf => "Protobuf",
            Self::GraphQl => "GraphQL",
            Self::Prisma => "Prisma",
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
}

/// Extract definitions, references, and imports from an IDL schema file.
/// Malformed or partial input degrades gracefully and returns all valid facts
/// parsed before/around the malformed region.
pub fn parse(language: IdlLanguage, source: &str) -> IdlFacts {
    let lines = source.lines().count().max(1);
    let line_starts = compute_line_starts(source);
    let mut facts = IdlFacts {
        language,
        lines,
        definitions: Vec::new(),
        references: Vec::new(),
        imports: Vec::new(),
    };
    match language {
        IdlLanguage::Protobuf => parse_proto(source, &line_starts, &mut facts),
        IdlLanguage::GraphQl => parse_graphql(source, &line_starts, &mut facts),
        IdlLanguage::Prisma => parse_prisma(source, &line_starts, &mut facts),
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
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b';' | b',' | b'=' | b'.'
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
    parse_proto_items(
        source,
        line_starts,
        &tokens,
        &mut pos,
        &mut scope,
        None,
        false,
        facts,
    );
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

#[allow(clippy::too_many_arguments)]
fn parse_proto_items(
    source: &str,
    line_starts: &[usize],
    tokens: &[Tok],
    pos: &mut usize,
    scope: &mut Vec<String>,
    owner: Option<usize>,
    in_block: bool,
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
                    *pos += 1;
                    scope.push(msg_name);
                    let end_byte = parse_proto_items(
                        source,
                        line_starts,
                        tokens,
                        pos,
                        scope,
                        Some(def_id),
                        true,
                        facts,
                    );
                    scope.pop();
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
                *pos += 1;
                last_end =
                    parse_proto_items(source, line_starts, tokens, pos, scope, owner, true, facts);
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
                *pos += 1;
                last_end =
                    parse_proto_items(source, line_starts, tokens, pos, scope, owner, true, facts);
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
                if *pos < tokens.len() && tokens[*pos].is_punct(b',') {
                    *pos += 1;
                }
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
                        *pos += 1;
                        scope.push(group_name);
                        let end_byte = parse_proto_items(
                            source,
                            line_starts,
                            tokens,
                            pos,
                            scope,
                            Some(def_id),
                            true,
                            facts,
                        );
                        scope.pop();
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
                    if *pos < tokens.len() && tokens[*pos].is_kw(source, "stream") {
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
                        if *pos < tokens.len() && tokens[*pos].is_kw(source, "stream") {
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
                let end_byte = if *pos < tokens.len() && tokens[*pos].is_punct(b'{') {
                    let close_end = skip_balanced(tokens, pos, b'{', b'}');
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
                // Collect argument type references on directive definitions if any, or skip cleanly.
                parse_graphql_arg_refs(source, line_starts, &tokens, &mut pos, &mut Vec::new());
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

            let owner = if is_extend {
                facts.references.push(Reference {
                    name: type_name.clone(),
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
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
            let owner = if is_extend {
                facts.references.push(Reference {
                    name: input_name,
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                None
            } else {
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..header_end,
                    signature_start: start_byte,
                    header_end,
                    name: input_name.clone(),
                    kind: "input".to_owned(),
                    path: input_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, header_end),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                Some(def_id)
            };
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
                facts.references.push(Reference {
                    name: enum_name,
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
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
            let owner = if is_extend {
                facts.references.push(Reference {
                    name: union_name,
                    from: None,
                    line: line_of(line_starts, name_tok.start),
                    kind: Kind::Reference,
                    qualifier: None,
                    target: None,
                });
                None
            } else {
                let def_id = facts.definitions.len();
                facts.definitions.push(Definition {
                    bytes: start_byte..end_byte,
                    signature_start: start_byte,
                    header_end,
                    name: union_name.clone(),
                    kind: "union".to_owned(),
                    path: union_name,
                    start: line_of(line_starts, start_byte),
                    end: span_end_line(line_starts, start_byte, end_byte),
                    declaration: line_of(line_starts, name_tok.start),
                    test: false,
                });
                Some(def_id)
            };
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
                    let end_byte = if kind == "enum" {
                        skip_balanced(&tokens, &mut pos, b'{', b'}')
                    } else {
                        pos += 1;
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

    while *pos < tokens.len() {
        let tok = tokens[*pos];
        if tok.is_punct(b'}') {
            last_end = tok.end;
            *pos += 1;
            return last_end;
        }
        // Block attribute `@@index(...)`, `@@map(...)`, etc.
        if tok.is_punct(b'@') {
            skip_prisma_attribute(tokens, pos);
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

    last_end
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
            vec!["Customer", "OrderItem", "Address", "OrderStatus"]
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
}
