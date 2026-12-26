use std::fmt::Write as _;

use proc_macro2::Span;
use serde::{Deserialize, Serialize};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Expr, Item, Pat, Token, Type, UseTree};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Symbol {
    #[serde(skip)]
    pub bytes: std::ops::Range<usize>,
    pub name: String,
    pub path: Vec<String>,
    pub kind: String,
    pub start: usize,
    pub end: usize,
    pub declaration: usize,
    pub test: bool,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum Kind {
    Call,
    Method,
    Reference,
    Import,
    Route,
    Data,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub path: Vec<String>,
    pub module: Vec<String>,
    pub from: Option<usize>,
    pub kind: Kind,
    pub line: usize,
    pub inferred_receiver: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Import {
    pub module: Vec<String>,
    pub from: Option<usize>,
    pub alias: Option<String>,
    pub path: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModuleFile {
    pub path: Vec<String>,
    pub override_path: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TypeRef {
    pub path: Vec<String>,
    #[serde(default)]
    pub wrap: u8,
    #[serde(default)]
    pub is_async: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SymbolType {
    pub symbol: usize,
    pub module_len: usize,
    pub ty: TypeRef,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub owner: usize,
    pub name: String,
    pub ty: TypeRef,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReceiverRoot {
    Type { path: Vec<String>, wrap: u8 },
    Call(Vec<String>),
    Value(Vec<String>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReceiverStep {
    Unwrap,
    Await,
    Field(String),
    Method(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReceiverChain {
    pub reference: usize,
    pub root: ReceiverRoot,
    pub steps: Vec<ReceiverStep>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
}

impl HttpMethod {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("GET") {
            Some(Self::Get)
        } else if trimmed.eq_ignore_ascii_case("POST") {
            Some(Self::Post)
        } else if trimmed.eq_ignore_ascii_case("PUT") {
            Some(Self::Put)
        } else if trimmed.eq_ignore_ascii_case("PATCH") {
            Some(Self::Patch)
        } else if trimmed.eq_ignore_ascii_case("DELETE") {
            Some(Self::Delete)
        } else if trimmed.eq_ignore_ascii_case("HEAD") {
            Some(Self::Head)
        } else if trimmed.eq_ignore_ascii_case("OPTIONS") {
            Some(Self::Options)
        } else {
            None
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
        }
    }
}

/// Normalizes an HTTP route template or client URL path: strips `?query` and
/// `#hash` fragments outside `${...}` interpolations, collapses redundant and
/// trailing slashes, and canonicalizes parameter segments (`:id`, `{id}`,
/// `<int:id>`, `[id]`, `*path`, `${expr}`) to `:param`.
pub fn normalize_route_template(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut end = bytes.len();
    let mut brace_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                brace_depth += 1;
                i += 2;
                continue;
            }
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'?' | b'#' if brace_depth == 0 => {
                end = i;
                break;
            }
            b'\n' | b'\r' | b'\t' | b'\\' => return None,
            _ => {}
        }
        i += 1;
    }
    if brace_depth != 0 {
        return None;
    }
    let path_part = &trimmed[..end];
    let mut segments: Vec<&str> = Vec::new();
    let pbytes = path_part.as_bytes();
    let mut seg_start = 0usize;
    let mut depth = 0usize;
    let mut j = 0usize;
    while j <= pbytes.len() {
        let is_sep = j == pbytes.len() || (pbytes[j] == b'/' && depth == 0);
        if is_sep {
            let seg = &path_part[seg_start..j];
            if !seg.is_empty() {
                if is_route_param_segment(seg) {
                    segments.push(":param");
                } else {
                    if seg.bytes().any(|b| {
                        b.is_ascii_whitespace()
                            || b.is_ascii_control()
                            || matches!(
                                b,
                                b'\\' | b'"' | b'\'' | b'`' | b'$' | b'{' | b'}' | b'<' | b'>'
                            )
                    }) {
                        return None;
                    }
                    segments.push(seg);
                }
            }
            seg_start = j + 1;
            j += 1;
            continue;
        }
        match pbytes[j] {
            b'$' if pbytes.get(j + 1) == Some(&b'{') => {
                depth += 1;
                j += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        j += 1;
    }
    if segments.is_empty() {
        Some("/".to_owned())
    } else {
        Some(format!("/{}", segments.join("/")))
    }
}

fn is_route_param_segment(seg: &str) -> bool {
    (seg.starts_with(':') && seg.len() > 1)
        || seg.starts_with('*')
        || (seg.starts_with('{') && seg.ends_with('}') && seg.len() >= 3)
        || (seg.starts_with('<') && seg.ends_with('>') && seg.len() >= 3)
        || (seg.starts_with('[') && seg.ends_with(']') && seg.len() >= 3)
        || (seg.starts_with("${") && seg.ends_with('}') && seg.len() >= 4)
}

/// Joins an optional router/controller prefix with a sub-path and normalizes the
/// resulting HTTP route template.
pub fn join_route_paths(prefix: &str, subpath: &str) -> Option<String> {
    let prefix = prefix.trim().trim_end_matches('/');
    let subpath = subpath.trim();
    if prefix.is_empty() {
        if subpath.is_empty() {
            return None;
        }
        let rooted = if subpath.starts_with('/') {
            subpath.to_owned()
        } else {
            format!("/{subpath}")
        };
        return normalize_route_template(&rooted);
    }
    let rooted_prefix = if prefix.starts_with('/') {
        prefix.to_owned()
    } else {
        format!("/{prefix}")
    };
    let joined = if subpath.is_empty() || subpath == "/" {
        rooted_prefix
    } else if subpath.starts_with('/') {
        format!("{rooted_prefix}{subpath}")
    } else {
        format!("{rooted_prefix}/{subpath}")
    };
    normalize_route_template(&joined)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RouteHandler {
    /// A symbol declared directly in this file (e.g. `#[get("/...")] fn list()`).
    Symbol(usize),
    /// A Rust path expression referencing a handler (e.g. `.route("/...", get(handlers::list))`).
    Path {
        module: Vec<String>,
        from: Option<usize>,
        path: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RustRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<HttpMethod>,
    pub path: String,
    pub handler: RouteHandler,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Syntax {
    #[serde(skip)]
    pub use_ranges: Vec<std::ops::Range<usize>>,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub imports: Vec<Import>,
    pub modules: Vec<ModuleFile>,
    #[serde(default)]
    pub symbol_types: Vec<SymbolType>,
    #[serde(default)]
    pub fields: Vec<Field>,
    #[serde(default)]
    pub receivers: Vec<ReceiverChain>,
    #[serde(default)]
    pub routes: Vec<RustRoute>,
}

/// Delimiter nesting or a run of operators longer than this is reported as a
/// parse error instead of recursing through syn. rustc itself stops compiling
/// before 3,000 nested parentheses.
const MAX_NESTING: usize = 1024;

/// `syn::parse_file`, with a nesting check on the tokens before syn recurses
/// through them.
pub fn parse_file(text: &str) -> syn::Result<syn::File> {
    use proc_macro2::TokenTree;
    let mut content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut shebang = None;
    if content.starts_with("#!") && !skip_trivia(&content[2..]).starts_with('[') {
        let end = content.find('\n').unwrap_or(content.len());
        shebang = Some(content[..end].to_owned());
        content = &content[end..];
    }
    let tokens: proc_macro2::TokenStream = content.parse()?;
    let mut levels = Vec::with_capacity(16);
    levels.push(tokens.clone().into_iter());
    // Prefix operators such as `!!!x` nest without delimiters.
    let mut operators = 0;
    while let Some(level) = levels.last_mut() {
        let token = level.next();
        operators = match &token {
            Some(TokenTree::Punct(_)) => operators + 1,
            _ => 0,
        };
        let too_deep = match token {
            Some(TokenTree::Group(group)) if levels.len() > MAX_NESTING => Some(group.span_open()),
            Some(TokenTree::Group(group)) => {
                levels.push(group.stream().into_iter());
                None
            }
            Some(punct) if operators > MAX_NESTING => Some(punct.span()),
            Some(_) => None,
            None => {
                levels.pop();
                None
            }
        };
        if let Some(span) = too_deep {
            return Err(syn::Error::new(
                span,
                format!("nesting deeper than {MAX_NESTING} levels"),
            ));
        }
    }
    let mut file: syn::File = syn::parse2(tokens)?;
    file.shebang = shebang;
    Ok(file)
}

/// Whitespace and non-doc comments, as `syn::parse_file` skips them to tell a
/// shebang from an inner attribute.
fn skip_trivia(mut s: &str) -> &str {
    loop {
        let trimmed =
            s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{200e}' || c == '\u{200f}');
        if trimmed.starts_with("//")
            && (!trimmed.starts_with("///") || trimmed.starts_with("////"))
            && !trimmed.starts_with("//!")
        {
            s = trimmed.find('\n').map_or("", |end| &trimmed[end + 1..]);
        } else if let Some(rest) = trimmed.strip_prefix("/**/") {
            s = rest;
        } else if trimmed.starts_with("/*")
            && (!trimmed.starts_with("/**") || trimmed.starts_with("/***"))
            && !trimmed.starts_with("/*!")
        {
            let bytes = trimmed.as_bytes();
            let (mut depth, mut i) = (0, 0);
            loop {
                match bytes.get(i..i + 2) {
                    Some(b"/*") => depth += 1,
                    Some(b"*/") => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Some(_) => {
                        i += 1;
                        continue;
                    }
                    None => return trimmed,
                }
                i += 2;
            }
            s = &trimmed[i + 2..];
        } else {
            return trimmed;
        }
    }
}

pub fn parse(text: &str) -> syn::Result<Syntax> {
    extract(text, false)
}

/// [`parse`], also reading the body of every macro call that parses as
/// comma-separated expressions, such as `ensure!(cond, "{}", detail())`. The
/// index does not, because a macro may give those tokens another meaning.
pub fn parse_macros(text: &str) -> syn::Result<Syntax> {
    extract(text, true)
}

fn extract(text: &str, every_macro: bool) -> syn::Result<Syntax> {
    let file = parse_file(text)?;
    let item_count = file.items.len();
    let mut visitor = Extractor {
        syntax: Syntax {
            use_ranges: Vec::new(),
            symbols: Vec::with_capacity(item_count),
            references: Vec::with_capacity(item_count.saturating_mul(4)),
            imports: Vec::new(),
            modules: Vec::new(),
            symbol_types: Vec::new(),
            fields: Vec::new(),
            receivers: Vec::new(),
            routes: Vec::new(),
        },
        locals: Vec::with_capacity(32),
        scope_starts: Vec::with_capacity(16),
        scratch: String::with_capacity(64),
        every_macro,
        ..Extractor::default()
    };
    visitor.visit_file(&file);
    let offset = usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8()
        + file.shebang.as_ref().map_or(0, String::len);
    if offset > 0 {
        for range in visitor
            .syntax
            .use_ranges
            .iter_mut()
            .chain(visitor.syntax.symbols.iter_mut().map(|s| &mut s.bytes))
        {
            range.start += offset;
            range.end += offset;
        }
    }
    Ok(visitor.syntax)
}

/// Where and why `text` fails to parse as a Rust file, as a byte range of `text`
/// and syn's message, or `None` when it parses.
pub fn first_error(text: &str) -> Option<(std::ops::Range<usize>, String)> {
    let error = parse_file(text).err()?;
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut offset = text.len() - content.len();
    if content.starts_with("#!") && !skip_trivia(&content[2..]).starts_with('[') {
        offset += content.find('\n').unwrap_or(content.len());
    }
    let span = error.span();
    // An error with no source location, such as the end of the input, has the
    // call-site span, which has no source text.
    let bytes = match span.source_text() {
        Some(_) => span.byte_range(),
        None => text.len() - offset..text.len() - offset,
    };
    let start = (bytes.start + offset).min(text.len());
    let end = (bytes.end + offset).clamp(start, text.len());
    let mut message = error.to_string();
    // The lexer names no cause, but it stops at the token it could not close.
    if message == "cannot parse string into token stream" {
        let rest = text.get(start..).unwrap_or_default();
        message = match rest.chars().next() {
            Some(open @ ('{' | '(' | '[')) => format!("unclosed `{open}`"),
            Some(close @ ('}' | ')' | ']')) => format!("unmatched `{close}`"),
            Some('"') => "unterminated string".into(),
            _ if rest.starts_with("/*") => "unterminated block comment".into(),
            _ => "invalid token".into(),
        };
    }
    Some((start..end, message))
}

/// Cap on postfix steps tracked in one deferred receiver chain, so deeply
/// chained builder expressions stay bounded in memory and index cache size.
const MAX_CHAIN_STEPS: usize = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalType {
    /// Concrete type path with `wrap == 0`, resolved directly without a chain.
    Direct(Vec<String>),
    /// Deferred receiver chain evaluated against whole-workspace facts.
    Chain {
        root: ReceiverRoot,
        steps: Vec<ReceiverStep>,
    },
}

impl LocalType {
    fn with_step(self, step: ReceiverStep) -> Option<Self> {
        match self {
            Self::Direct(path) => Some(Self::Chain {
                root: ReceiverRoot::Type { path, wrap: 0 },
                steps: vec![step],
            }),
            Self::Chain { root, mut steps } => {
                if steps.len() >= MAX_CHAIN_STEPS {
                    return None;
                }
                steps.push(step);
                Some(Self::Chain { root, steps })
            }
        }
    }

    fn unwrap_once(self) -> Option<Self> {
        match self {
            Self::Chain {
                root: ReceiverRoot::Type { path, wrap },
                steps,
            } if steps.is_empty() && wrap > 0 => {
                if wrap == 1 {
                    Some(Self::Direct(path))
                } else {
                    Some(Self::Chain {
                        root: ReceiverRoot::Type {
                            path,
                            wrap: wrap - 1,
                        },
                        steps,
                    })
                }
            }
            other => other.with_step(ReceiverStep::Unwrap),
        }
    }
}

#[derive(Default)]
struct Extractor {
    syntax: Syntax,
    module: Vec<String>,
    symbol: Option<usize>,
    owner: Option<Vec<String>>,
    /// Flat stack of local bindings across nested lexical scopes.
    locals: Vec<(String, Option<LocalType>)>,
    scope_starts: Vec<usize>,
    /// Start index in `locals` visible to the current item (nested items cannot
    /// capture outer function locals).
    locals_floor: usize,
    /// Flat stack of generic type parameters in scope for the current item/fn.
    generics: Vec<String>,
    /// Start index in `generics` visible to the current item.
    generics_floor: usize,
    /// Reusable buffer for allocation-free `Ident` formatting during lookups.
    scratch: String,
    /// Whether to read the body of any macro call, not only the standard ones.
    every_macro: bool,
    /// Whether the pattern being bound may fail to match, as in a `match` arm.
    refutable: bool,
    /// Enclosing Axum `.nest("/prefix", ...)` route prefixes.
    route_prefixes: Vec<String>,
}

impl Extractor {
    fn with_symbol(
        &mut self,
        ident: &syn::Ident,
        kind: &str,
        span: Span,
        test: bool,
        walk: impl FnOnce(&mut Self),
    ) {
        let name = identifier(ident);
        let mut path = if matches!(kind, "method" | "associated type" | "associated constant")
            && let Some(owner) = &self.owner
            && let Some(owner_name) = owner.last()
        {
            let mut path = Vec::with_capacity(self.module.len() + 2);
            path.extend(self.module.iter().cloned());
            path.push(owner_name.clone());
            path
        } else if matches!(kind, "function" | "macro")
            && let Some(parent) = self.symbol
            && self.syntax.symbols[parent].kind != "module"
        {
            let parent_path = &self.syntax.symbols[parent].path;
            let mut path = Vec::with_capacity(parent_path.len() + 1);
            path.extend(parent_path.iter().cloned());
            path
        } else {
            let mut path = Vec::with_capacity(self.module.len() + 1);
            path.extend(self.module.iter().cloned());
            path
        };
        path.push(name.clone());
        let start = span.start().line;
        let end = span.end();
        let end = if end.column == 0 && end.line > start {
            end.line - 1
        } else {
            end.line
        };
        let previous = self.symbol.replace(self.syntax.symbols.len());
        self.syntax.symbols.push(Symbol {
            bytes: span.byte_range(),
            name,
            path,
            kind: kind.to_owned(),
            start,
            end,
            declaration: ident.span().start().line,
            test,
        });
        walk(self);
        self.symbol = previous;
    }

    fn reference(
        &mut self,
        mut path: Vec<String>,
        kind: Kind,
        span: Span,
        inferred_receiver: bool,
    ) {
        if path.is_empty() {
            return;
        }
        if path[0] == "Self" {
            let Some(owner) = &self.owner else { return };
            let mut resolved = Vec::with_capacity(owner.len() + path.len() - 1);
            resolved.extend(owner.iter().cloned());
            resolved.extend(path.into_iter().skip(1));
            path = resolved;
        } else if path.len() == 1
            && matches!(kind, Kind::Call | Kind::Reference)
            && self.local(&path[0]).is_some()
        {
            return;
        }
        self.syntax.references.push(Reference {
            path,
            module: self.module.clone(),
            from: self.symbol,
            kind,
            line: span.start().line,
            inferred_receiver,
        });
    }

    /// Records a reference from a `syn::Path` without allocating when a single
    /// segment names a local binding or `Self` without an enclosing owner.
    fn reference_path(
        &mut self,
        path: &syn::Path,
        kind: Kind,
        span: Span,
        inferred_receiver: bool,
    ) {
        let Some(first) = path.segments.first() else {
            return;
        };
        let resolved = if first.ident == "Self" {
            let Some(owner) = &self.owner else { return };
            let mut resolved = Vec::with_capacity(owner.len() + path.segments.len() - 1);
            resolved.extend(owner.iter().cloned());
            resolved.extend(path.segments.iter().skip(1).map(|s| identifier(&s.ident)));
            resolved
        } else if path.segments.len() == 1 && matches!(kind, Kind::Call | Kind::Reference) {
            let name = ident_str(&first.ident, &mut self.scratch);
            if self.locals[self.locals_floor..]
                .iter()
                .rev()
                .any(|(local, _)| local == name)
            {
                return;
            }
            vec![name.to_owned()]
        } else {
            path_parts(path)
        };
        self.syntax.references.push(Reference {
            path: resolved,
            module: self.module.clone(),
            from: self.symbol,
            kind,
            line: span.start().line,
            inferred_receiver,
        });
    }

    fn local(&self, name: &str) -> Option<&Option<LocalType>> {
        self.locals[self.locals_floor..]
            .iter()
            .rev()
            .find(|(local, _)| local == name)
            .map(|(_, ty)| ty)
    }

    fn with_generics(&mut self, generics: &syn::Generics, walk: impl FnOnce(&mut Self)) {
        let saved = self.generics.len();
        for param in &generics.params {
            if let syn::GenericParam::Type(ty) = param {
                self.generics.push(identifier(&ty.ident));
            }
        }
        walk(self);
        self.generics.truncate(saved);
    }

    fn is_generic(&self, name: &str) -> bool {
        self.generics[self.generics_floor..]
            .iter()
            .any(|generic| generic == name)
    }

    fn expand_self_parts(&self, parts: Vec<String>) -> Option<Vec<String>> {
        if parts.first().is_some_and(|first| first == "Self") {
            let owner = self.owner.as_ref()?;
            let mut resolved = Vec::with_capacity(owner.len() + parts.len() - 1);
            resolved.extend(owner.iter().cloned());
            resolved.extend(parts.into_iter().skip(1));
            Some(resolved)
        } else if parts.is_empty() {
            None
        } else {
            Some(parts)
        }
    }

    fn expand_self_path(&self, path: &syn::Path) -> Option<Vec<String>> {
        self.expand_self_parts(path_parts(path))
    }

    fn extract_type_ref(
        &self,
        ty: &Type,
        filter_generics: bool,
        is_async: bool,
    ) -> Option<TypeRef> {
        let (path, wrap) = self.extract_type_inner(ty, filter_generics, 0)?;
        Some(TypeRef {
            path,
            wrap,
            is_async,
        })
    }

    fn extract_type_inner(
        &self,
        ty: &Type,
        filter_generics: bool,
        wrap: u8,
    ) -> Option<(Vec<String>, u8)> {
        match ty {
            Type::Reference(reference) => {
                self.extract_type_inner(&reference.elem, filter_generics, wrap)
            }
            Type::Paren(paren) => self.extract_type_inner(&paren.elem, filter_generics, wrap),
            Type::Group(group) => self.extract_type_inner(&group.elem, filter_generics, wrap),
            Type::Path(path) if path.qself.is_none() => {
                if wrap < 3
                    && let Some(last) = path.path.segments.last()
                    && (last.ident == "Option" || last.ident == "Result")
                    && let syn::PathArguments::AngleBracketed(args) = &last.arguments
                    && let Some(inner) = args.args.iter().find_map(|arg| match arg {
                        syn::GenericArgument::Type(inner) => Some(inner),
                        _ => None,
                    })
                {
                    return self.extract_type_inner(inner, filter_generics, wrap + 1);
                }
                let expanded = self.expand_self_path(&path.path)?;
                if filter_generics && expanded.len() == 1 && self.is_generic(&expanded[0]) {
                    return None;
                }
                Some((expanded, wrap))
            }
            _ => None,
        }
    }

    fn local_type_from_syn(&self, ty: &Type) -> Option<LocalType> {
        let extracted = self.extract_type_ref(ty, false, false)?;
        if extracted.wrap == 0 {
            Some(LocalType::Direct(extracted.path))
        } else {
            Some(LocalType::Chain {
                root: ReceiverRoot::Type {
                    path: extracted.path,
                    wrap: extracted.wrap,
                },
                steps: Vec::new(),
            })
        }
    }

    fn record_symbol_type(&mut self, symbol: usize, ty: &Type, is_async: bool) {
        if let Some(ty) = self.extract_type_ref(ty, true, is_async) {
            self.syntax.symbol_types.push(SymbolType {
                symbol,
                module_len: self.module.len(),
                ty,
            });
        }
    }

    fn record_struct_fields(&mut self, owner: usize, fields: &syn::Fields) {
        match fields {
            syn::Fields::Named(named) => {
                for field in &named.named {
                    if let Some(ident) = &field.ident
                        && let Some(ty) = self.extract_type_ref(&field.ty, true, false)
                    {
                        self.syntax.fields.push(Field {
                            owner,
                            name: identifier(ident),
                            ty,
                        });
                    }
                }
            }
            syn::Fields::Unnamed(unnamed) => {
                for (index, field) in unnamed.unnamed.iter().enumerate() {
                    if let Some(ty) = self.extract_type_ref(&field.ty, true, false) {
                        self.syntax.fields.push(Field {
                            owner,
                            name: index.to_string(),
                            ty,
                        });
                    }
                }
            }
            syn::Fields::Unit => {}
        }
    }

    fn if_then_type(&mut self, branch: &syn::ExprIf) -> Option<LocalType> {
        if !contains_expr_let(&branch.cond) {
            return tail_expr_without_bindings(&branch.then_branch)
                .and_then(|tail| self.expr_type(tail));
        }
        if let Expr::Let(let_expr) = branch.cond.as_ref() {
            let val_ty = self.expr_type(&let_expr.expr);
            self.push_scope();
            self.bind_refutable_with(&let_expr.pat, val_ty);
            let ty = tail_expr_without_bindings(&branch.then_branch)
                .and_then(|tail| self.expr_type(tail));
            self.pop_scope();
            return ty;
        }
        None
    }

    fn expr_type(&mut self, expr: &Expr) -> Option<LocalType> {
        match expr {
            Expr::Paren(paren) => self.expr_type(&paren.expr),
            Expr::Group(group) => self.expr_type(&group.expr),
            Expr::Reference(reference) => self.expr_type(&reference.expr),
            Expr::Block(block) if block.label.is_none() => {
                tail_expr_without_bindings(&block.block).and_then(|tail| self.expr_type(tail))
            }
            Expr::Unsafe(block) => {
                tail_expr_without_bindings(&block.block).and_then(|tail| self.expr_type(tail))
            }
            Expr::Struct(value) => self.expand_self_path(&value.path).map(LocalType::Direct),
            Expr::Path(path) if path.qself.is_none() => {
                if path.path.is_ident("self") {
                    return self.owner.clone().map(LocalType::Direct);
                }
                if let Some(ident) = path.path.get_ident() {
                    let name = ident_str(ident, &mut self.scratch);
                    if let Some((_, ty)) = self.locals[self.locals_floor..]
                        .iter()
                        .rev()
                        .find(|(local, _)| local == name)
                    {
                        return ty.clone();
                    }
                    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                        return Some(LocalType::Chain {
                            root: ReceiverRoot::Value(vec![name.to_owned()]),
                            steps: Vec::new(),
                        });
                    }
                    return None;
                }
                self.expand_self_path(&path.path)
                    .map(|path| LocalType::Chain {
                        root: ReceiverRoot::Value(path),
                        steps: Vec::new(),
                    })
            }
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return None;
                };
                if let Some(qself) = &path.qself {
                    let owner = self.extract_type_ref(&qself.ty, false, false)?;
                    if owner.wrap != 0 {
                        return None;
                    }
                    let last = path.path.segments.last()?;
                    let mut full = owner.path;
                    full.push(identifier(&last.ident));
                    return Some(LocalType::Chain {
                        root: ReceiverRoot::Call(full),
                        steps: Vec::new(),
                    });
                }
                if path.path.segments.len() == 1 {
                    let name = ident_str(&path.path.segments[0].ident, &mut self.scratch);
                    if self.locals[self.locals_floor..]
                        .iter()
                        .rev()
                        .any(|(local, _)| local == name)
                    {
                        return None;
                    }
                }
                if call.args.len() == 1 && is_some_or_ok_path(&path.path) {
                    return match self.expr_type(&call.args[0])? {
                        LocalType::Direct(p) => Some(LocalType::Chain {
                            root: ReceiverRoot::Type { path: p, wrap: 1 },
                            steps: Vec::new(),
                        }),
                        LocalType::Chain {
                            root: ReceiverRoot::Type { path: p, wrap },
                            steps,
                        } if steps.is_empty() && wrap < 3 => Some(LocalType::Chain {
                            root: ReceiverRoot::Type {
                                path: p,
                                wrap: wrap + 1,
                            },
                            steps,
                        }),
                        _ => None,
                    };
                }
                self.expand_self_path(&path.path)
                    .map(|path| LocalType::Chain {
                        root: ReceiverRoot::Call(path),
                        steps: Vec::new(),
                    })
            }
            Expr::Try(tried) => self.expr_type(&tried.expr)?.unwrap_once(),
            Expr::Await(awaited) => self
                .expr_type(&awaited.base)?
                .with_step(ReceiverStep::Await),
            Expr::Field(field) => {
                let name = match &field.member {
                    syn::Member::Named(ident) => identifier(ident),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                self.expr_type(&field.base)?
                    .with_step(ReceiverStep::Field(name))
            }
            Expr::MethodCall(call) => self
                .expr_type(&call.receiver)?
                .with_step(ReceiverStep::Method(identifier(&call.method))),
            Expr::If(branch) => {
                let (_, else_expr) = branch.else_branch.as_ref()?;
                let then_div = block_diverges(&branch.then_branch);
                let else_div = expr_diverges(else_expr);
                if then_div && !else_div {
                    self.expr_type(else_expr)
                } else if else_div && !then_div {
                    self.if_then_type(branch)
                } else if !then_div && !else_div {
                    let then_ty = self.if_then_type(branch)?;
                    let else_ty = self.expr_type(else_expr)?;
                    (then_ty == else_ty).then_some(then_ty)
                } else {
                    None
                }
            }
            Expr::Match(matched) => {
                let scrutinee = self.expr_type(&matched.expr);
                let mut agreed: Option<LocalType> = None;
                for arm in &matched.arms {
                    if expr_diverges(&arm.body) {
                        continue;
                    }
                    self.push_scope();
                    self.bind_refutable_with(&arm.pat, scrutinee.clone());
                    let arm_ty = self.expr_type(&arm.body);
                    self.pop_scope();
                    let arm_ty = arm_ty?;
                    match &agreed {
                        Some(prev) if prev != &arm_ty => return None,
                        None => agreed = Some(arm_ty),
                        Some(_) => {}
                    }
                }
                agreed
            }
            _ => None,
        }
    }

    fn push_scope(&mut self) {
        self.scope_starts.push(self.locals.len());
    }

    fn pop_scope(&mut self) {
        let start = self.scope_starts.pop().unwrap_or(0);
        self.locals.truncate(start);
    }

    fn bind(&mut self, pattern: &Pat, ty: Option<LocalType>) {
        match pattern {
            Pat::Ident(binding) => {
                // A plain uppercase name in a pattern that may fail to match is a
                // constant, unit struct or variant to compare with, not a binding.
                if self.refutable
                    && binding.by_ref.is_none()
                    && binding.mutability.is_none()
                    && binding.subpat.is_none()
                    && ident_str(&binding.ident, &mut self.scratch)
                        .starts_with(|c: char| c.is_ascii_uppercase())
                {
                    return;
                }
                if !self.scope_starts.is_empty() {
                    let name = identifier(&binding.ident);
                    if let Some((_, subpat)) = &binding.subpat {
                        self.locals.push((name, ty.clone()));
                        self.bind(subpat, ty);
                    } else {
                        self.locals.push((name, ty));
                    }
                } else if let Some((_, subpat)) = &binding.subpat {
                    self.bind(subpat, ty);
                }
            }
            Pat::Type(annotated) => {
                let annotated_ty = if matches!(annotated.ty.as_ref(), Type::Infer(_)) {
                    ty
                } else {
                    self.local_type_from_syn(&annotated.ty)
                };
                self.bind(&annotated.pat, annotated_ty);
            }
            Pat::Tuple(tuple) => tuple.elems.iter().for_each(|item| self.bind(item, None)),
            Pat::TupleStruct(tuple) => {
                if tuple.elems.len() == 1 && is_some_or_ok_path(&tuple.path) {
                    let inner = ty.and_then(LocalType::unwrap_once);
                    self.bind(&tuple.elems[0], inner);
                } else {
                    tuple.elems.iter().for_each(|item| self.bind(item, None));
                }
            }
            Pat::Struct(record) => record
                .fields
                .iter()
                .for_each(|field| self.bind(&field.pat, None)),
            Pat::Slice(slice) => slice.elems.iter().for_each(|item| self.bind(item, None)),
            Pat::Or(alternatives) => alternatives
                .cases
                .iter()
                .for_each(|item| self.bind(item, None)),
            Pat::Reference(reference) => self.bind(&reference.pat, ty),
            Pat::Paren(paren) => self.bind(&paren.pat, ty),
            _ => {}
        }
    }

    fn bind_refutable(&mut self, pattern: &Pat) {
        self.bind_refutable_with(pattern, None);
    }

    fn bind_refutable_with(&mut self, pattern: &Pat, ty: Option<LocalType>) {
        self.refutable = true;
        self.bind(pattern, ty);
        self.refutable = false;
    }

    fn signature(&mut self, signature: &syn::Signature, walk: impl FnOnce(&mut Self)) {
        self.with_generics(&signature.generics, |this| {
            if let Some(symbol) = this.symbol
                && let syn::ReturnType::Type(_, ty) = &signature.output
            {
                this.record_symbol_type(symbol, ty, signature.asyncness.is_some());
            }
            this.push_scope();
            for parameter in &signature.inputs {
                if let syn::FnArg::Typed(parameter) = parameter {
                    let ty = this.local_type_from_syn(&parameter.ty);
                    this.bind(&parameter.pat, ty);
                }
            }
            walk(this);
            this.pop_scope();
        });
    }

    fn combined_route_prefix(&self) -> String {
        let mut out = String::new();
        for part in &self.route_prefixes {
            let trimmed = part.trim().trim_matches('/');
            if !trimmed.is_empty() {
                out.push('/');
                out.push_str(trimmed);
            }
        }
        out
    }

    fn record_attr_routes(&mut self, attrs: &[syn::Attribute], symbol: usize) {
        let prefix = self.combined_route_prefix();
        for attr in attrs {
            let Some(last) = attr.path().segments.last() else {
                continue;
            };
            let attr_name = raw_ident_str(&last.ident, &mut self.scratch).to_owned();
            let direct_method = HttpMethod::parse(&attr_name);
            let is_route_attr = attr_name == "route";
            if direct_method.is_none() && !is_route_attr {
                continue;
            }
            let syn::Meta::List(list) = &attr.meta else {
                continue;
            };
            let Ok((raw_path, methods)) = parse_rust_route_attr(list.tokens.clone(), direct_method)
            else {
                continue;
            };
            let Some(normalized) = join_route_paths(&prefix, &raw_path) else {
                continue;
            };
            if methods.is_empty() {
                self.syntax.routes.push(RustRoute {
                    method: None,
                    path: normalized,
                    handler: RouteHandler::Symbol(symbol),
                });
            } else {
                for method in methods {
                    self.syntax.routes.push(RustRoute {
                        method: Some(method),
                        path: normalized.clone(),
                        handler: RouteHandler::Symbol(symbol),
                    });
                }
            }
        }
    }

    fn record_axum_routes(&mut self, raw_path: &str, router_expr: &Expr) {
        let prefix = self.combined_route_prefix();
        let Some(normalized) = join_route_paths(&prefix, raw_path) else {
            return;
        };
        let mut pairs = Vec::new();
        extract_axum_handlers(router_expr, &mut pairs);
        for (method, path) in pairs {
            let Some(expanded) = self.expand_self_parts(path) else {
                continue;
            };
            self.syntax.routes.push(RustRoute {
                method,
                path: normalized.clone(),
                handler: RouteHandler::Path {
                    module: self.module.clone(),
                    from: self.symbol,
                    path: expanded,
                },
            });
        }
    }

    fn imports(&mut self, tree: &UseTree, prefix: &mut Vec<String>, span: Span) {
        let (alias, path) = match tree {
            UseTree::Path(part) => {
                let saved = prefix.len();
                prefix.push(identifier(&part.ident));
                self.imports(&part.tree, prefix, span);
                prefix.truncate(saved);
                return;
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.imports(item, prefix, item.span());
                }
                return;
            }
            UseTree::Glob(_) => (None, prefix.clone()),
            UseTree::Name(name) => {
                let name = identifier(&name.ident);
                if name == "self" {
                    (prefix.last().cloned(), prefix.clone())
                } else {
                    let mut path = Vec::with_capacity(prefix.len() + 1);
                    path.extend(prefix.iter().cloned());
                    path.push(name.clone());
                    (Some(name), path)
                }
            }
            UseTree::Rename(rename) => {
                let path = if rename.ident == "self" {
                    prefix.clone()
                } else {
                    let mut path = Vec::with_capacity(prefix.len() + 1);
                    path.extend(prefix.iter().cloned());
                    path.push(identifier(&rename.ident));
                    path
                };
                (Some(identifier(&rename.rename)), path)
            }
        };
        if alias.is_some() {
            self.reference(path.clone(), Kind::Import, span, false);
        }
        self.syntax.imports.push(Import {
            module: self.module.clone(),
            from: self.symbol,
            alias,
            path,
        });
    }
}

impl<'ast> Visit<'ast> for Extractor {
    fn visit_item(&mut self, item: &'ast Item) {
        let previous_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let previous_generics_floor =
            std::mem::replace(&mut self.generics_floor, self.generics.len());
        match item {
            Item::Fn(function) => self.with_symbol(
                &function.sig.ident,
                "function",
                item.span(),
                is_test(&function.attrs),
                |this| {
                    let symbol = this.symbol.unwrap();
                    this.record_attr_routes(&function.attrs, symbol);
                    this.signature(&function.sig, |this| visit::visit_item_fn(this, function));
                },
            ),
            Item::Mod(module) => {
                self.with_symbol(&module.ident, "module", item.span(), false, |this| {
                    let mod_name = this.syntax.symbols[this.symbol.unwrap()].name.clone();
                    this.module.push(mod_name);
                    if module.content.is_none() {
                        let override_path = module.attrs.iter().find_map(|attribute| {
                            if attribute.path().is_ident("path")
                                && let syn::Meta::NameValue(meta) = &attribute.meta
                                && let Expr::Lit(literal) = &meta.value
                                && let syn::Lit::Str(path) = &literal.lit
                            {
                                return Some(path.value());
                            }
                            None
                        });
                        this.syntax.modules.push(ModuleFile {
                            path: this.module.clone(),
                            override_path,
                        });
                    }
                    visit::visit_item_mod(this, module);
                    this.module.pop();
                })
            }
            Item::Impl(implementation) => {
                if let Some((_, path, _)) = &implementation.trait_ {
                    self.reference_path(path, Kind::Reference, path.span(), false);
                }
                self.with_generics(&implementation.generics, |this| {
                    let previous =
                        std::mem::replace(&mut this.owner, type_path(&implementation.self_ty));
                    visit::visit_item_impl(this, implementation);
                    this.owner = previous;
                });
            }
            Item::Struct(value) => {
                self.with_symbol(&value.ident, "struct", item.span(), false, |this| {
                    let owner = this.symbol.unwrap();
                    this.with_generics(&value.generics, |this| {
                        this.record_struct_fields(owner, &value.fields);
                        visit::visit_item_struct(this, value);
                    });
                })
            }
            Item::Enum(value) => {
                self.with_symbol(&value.ident, "enum", item.span(), false, |this| {
                    visit::visit_item_enum(this, value)
                })
            }
            Item::Union(value) => {
                self.with_symbol(&value.ident, "union", item.span(), false, |this| {
                    let owner = this.symbol.unwrap();
                    this.with_generics(&value.generics, |this| {
                        for field in &value.fields.named {
                            if let Some(ident) = &field.ident
                                && let Some(ty) = this.extract_type_ref(&field.ty, true, false)
                            {
                                this.syntax.fields.push(Field {
                                    owner,
                                    name: identifier(ident),
                                    ty,
                                });
                            }
                        }
                        visit::visit_item_union(this, value);
                    });
                })
            }
            Item::Trait(value) => {
                self.with_symbol(&value.ident, "trait", item.span(), false, |this| {
                    this.with_generics(&value.generics, |this| {
                        let trait_name = this.syntax.symbols[this.symbol.unwrap()].name.clone();
                        let previous = this.owner.replace(vec![trait_name]);
                        visit::visit_item_trait(this, value);
                        this.owner = previous;
                    });
                })
            }
            Item::TraitAlias(value) => {
                self.with_symbol(&value.ident, "trait alias", item.span(), false, |this| {
                    visit::visit_item_trait_alias(this, value)
                })
            }
            Item::Macro(value) => {
                if let Some(ident) = &value.ident {
                    self.with_symbol(ident, "macro", item.span(), false, |this| {
                        visit::visit_item_macro(this, value)
                    });
                } else {
                    visit::visit_item_macro(self, value);
                }
            }
            Item::Type(value) => {
                self.with_symbol(&value.ident, "type", item.span(), false, |this| {
                    let symbol = this.symbol.unwrap();
                    this.with_generics(&value.generics, |this| {
                        this.record_symbol_type(symbol, &value.ty, false);
                        visit::visit_item_type(this, value);
                    });
                })
            }
            Item::Const(value) => {
                self.with_symbol(&value.ident, "constant", item.span(), false, |this| {
                    let symbol = this.symbol.unwrap();
                    this.record_symbol_type(symbol, &value.ty, false);
                    visit::visit_item_const(this, value);
                })
            }
            Item::Static(value) => {
                self.with_symbol(&value.ident, "static", item.span(), false, |this| {
                    let symbol = this.symbol.unwrap();
                    this.record_symbol_type(symbol, &value.ty, false);
                    visit::visit_item_static(this, value);
                })
            }
            Item::Use(value) => {
                self.syntax.use_ranges.push(value.span().byte_range());
                let mut prefix = Vec::with_capacity(4);
                self.imports(&value.tree, &mut prefix, value.tree.span());
            }
            _ => visit::visit_item(self, item),
        }
        self.generics_floor = previous_generics_floor;
        self.locals_floor = previous_floor;
    }

    fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
        self.with_symbol(
            &method.sig.ident,
            "method",
            method.span(),
            is_test(&method.attrs),
            |this| {
                let symbol = this.symbol.unwrap();
                this.record_attr_routes(&method.attrs, symbol);
                this.signature(&method.sig, |this| visit::visit_impl_item_fn(this, method));
            },
        );
    }

    fn visit_impl_item_type(&mut self, item: &'ast syn::ImplItemType) {
        self.with_symbol(&item.ident, "associated type", item.span(), false, |this| {
            let symbol = this.symbol.unwrap();
            this.with_generics(&item.generics, |this| {
                this.record_symbol_type(symbol, &item.ty, false);
                visit::visit_impl_item_type(this, item);
            });
        });
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.with_symbol(
            &item.ident,
            "associated constant",
            item.span(),
            false,
            |this| {
                let symbol = this.symbol.unwrap();
                this.record_symbol_type(symbol, &item.ty, false);
                visit::visit_impl_item_const(this, item);
            },
        );
    }

    fn visit_trait_item_fn(&mut self, method: &'ast syn::TraitItemFn) {
        self.with_symbol(&method.sig.ident, "method", method.span(), false, |this| {
            this.signature(&method.sig, |this| visit::visit_trait_item_fn(this, method));
        });
    }

    fn visit_trait_item_type(&mut self, item: &'ast syn::TraitItemType) {
        self.with_symbol(&item.ident, "associated type", item.span(), false, |this| {
            visit::visit_trait_item_type(this, item)
        });
    }

    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        self.with_symbol(
            &item.ident,
            "associated constant",
            item.span(),
            false,
            |this| {
                let symbol = this.symbol.unwrap();
                this.record_symbol_type(symbol, &item.ty, false);
                visit::visit_trait_item_const(this, item);
            },
        );
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.push_scope();
        visit::visit_block(self, block);
        self.pop_scope();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        visit::visit_local(self, local);
        if matches!(local.pat, Pat::Wild(_)) {
            return;
        }
        let inferred = local
            .init
            .as_ref()
            .and_then(|init| self.expr_type(&init.expr));
        self.bind(&local.pat, inferred);
    }

    // Closure parameters, `for` patterns, `match` arms and `if let`/`while let`
    // bind locals for their body only, so a binding named like an item there is
    // no reference to the item, and a use after the body still is.
    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        self.push_scope();
        for input in &closure.inputs {
            self.visit_pat(input);
            // An annotation such as `&Box<Widget>` can name a wrapper rather than
            // the type whose methods the body calls, so the parameter stays untyped.
            let pattern = match input {
                Pat::Type(annotated) => annotated.pat.as_ref(),
                other => other,
            };
            self.bind(pattern, None);
        }
        if let syn::ReturnType::Type(_, ty) = &closure.output {
            self.visit_type(ty);
        }
        self.visit_expr(&closure.body);
        self.pop_scope();
    }

    fn visit_expr_for_loop(&mut self, looped: &'ast syn::ExprForLoop) {
        self.visit_expr(&looped.expr);
        self.push_scope();
        self.visit_pat(&looped.pat);
        self.bind(&looped.pat, None);
        self.visit_block(&looped.body);
        self.pop_scope();
    }

    fn visit_expr_match(&mut self, matched: &'ast syn::ExprMatch) {
        for attr in &matched.attrs {
            self.visit_attribute(attr);
        }
        self.visit_expr(&matched.expr);
        let scrutinee = self.expr_type(&matched.expr);
        for arm in &matched.arms {
            for attr in &arm.attrs {
                self.visit_attribute(attr);
            }
            self.push_scope();
            self.visit_pat(&arm.pat);
            self.bind_refutable_with(&arm.pat, scrutinee.clone());
            if let Some((_, guard)) = &arm.guard {
                self.visit_expr(guard);
            }
            self.visit_expr(&arm.body);
            self.pop_scope();
        }
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        self.push_scope();
        self.visit_pat(&arm.pat);
        self.bind_refutable(&arm.pat);
        if let Some((_, guard)) = &arm.guard {
            self.visit_expr(guard);
        }
        self.visit_expr(&arm.body);
        self.pop_scope();
    }

    /// Binds into the scope of the enclosing `if` or `while`.
    fn visit_expr_let(&mut self, value: &'ast syn::ExprLet) {
        self.visit_expr(&value.expr);
        let expr_ty = self.expr_type(&value.expr);
        self.visit_pat(&value.pat);
        self.bind_refutable_with(&value.pat, expr_ty);
    }

    fn visit_expr_if(&mut self, branch: &'ast syn::ExprIf) {
        self.push_scope();
        self.visit_expr(&branch.cond);
        self.visit_block(&branch.then_branch);
        self.pop_scope();
        if let Some((_, other)) = &branch.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, looped: &'ast syn::ExprWhile) {
        self.push_scope();
        self.visit_expr(&looped.cond);
        self.visit_block(&looped.body);
        self.pop_scope();
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(path) = call.func.as_ref()
            && path.qself.is_none()
        {
            self.reference_path(&path.path, Kind::Call, path.span(), false);
        } else {
            self.visit_expr(&call.func);
        }
        for arg in &call.args {
            self.visit_expr(arg);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = identifier(&call.method);
        match self.expr_type(&call.receiver) {
            Some(LocalType::Direct(mut owner)) => {
                owner.push(method.clone());
                self.reference(owner, Kind::Method, call.method.span(), false);
            }
            Some(LocalType::Chain { root, steps }) => {
                let ref_idx = self.syntax.references.len();
                self.reference(vec![method.clone()], Kind::Method, call.method.span(), true);
                if self.syntax.references.len() > ref_idx {
                    self.syntax.receivers.push(ReceiverChain {
                        reference: ref_idx,
                        root,
                        steps,
                    });
                }
            }
            None => {
                self.reference(vec![method.clone()], Kind::Method, call.method.span(), true);
            }
        }
        if method == "nest"
            && call.args.len() == 2
            && let Some(prefix) = expr_str_lit(&call.args[0])
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.visit_expr(&call.args[0]);
            self.route_prefixes.push(prefix);
            self.visit_expr(&call.args[1]);
            self.route_prefixes.pop();
            return;
        }
        if method == "route"
            && call.args.len() == 2
            && let Some(raw_path) = expr_str_lit(&call.args[0])
        {
            self.record_axum_routes(&raw_path, &call.args[1]);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        if path.qself.is_none() {
            self.reference_path(&path.path, Kind::Reference, path.span(), false);
        }
        visit::visit_expr_path(self, path);
    }

    fn visit_type_path(&mut self, path: &'ast syn::TypePath) {
        if path.qself.is_none() {
            self.reference_path(&path.path, Kind::Reference, path.span(), false);
        }
        visit::visit_type_path(self, path);
    }

    // Bounds in generics and where clauses, supertraits, `dyn Trait` and `impl Trait`.
    fn visit_trait_bound(&mut self, bound: &'ast syn::TraitBound) {
        self.reference_path(&bound.path, Kind::Reference, bound.path.span(), false);
        visit::visit_trait_bound(self, bound);
    }

    // Variant and struct patterns, such as `Status::Open(code)` or `Point { x, .. }`.
    // Plain path patterns already arrive through visit_expr_path.
    fn visit_pat_tuple_struct(&mut self, pattern: &'ast syn::PatTupleStruct) {
        if pattern.qself.is_none() {
            self.reference_path(&pattern.path, Kind::Reference, pattern.path.span(), false);
        }
        visit::visit_pat_tuple_struct(self, pattern);
    }

    fn visit_pat_struct(&mut self, pattern: &'ast syn::PatStruct) {
        if pattern.qself.is_none() {
            self.reference_path(&pattern.path, Kind::Reference, pattern.path.span(), false);
        }
        visit::visit_pat_struct(self, pattern);
    }

    fn visit_expr_struct(&mut self, value: &'ast syn::ExprStruct) {
        self.reference_path(&value.path, Kind::Reference, value.path.span(), false);
        visit::visit_expr_struct(self, value);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac.path.segments.last().map_or("", |segment| {
            raw_ident_str(&segment.ident, &mut self.scratch)
        });
        let standard = matches!(
            name,
            "assert"
                | "assert_eq"
                | "assert_ne"
                | "debug_assert"
                | "debug_assert_eq"
                | "debug_assert_ne"
                | "format"
                | "format_args"
                | "write"
                | "writeln"
                | "unreachable"
                | "todo"
                | "unimplemented"
                | "print"
                | "println"
                | "eprint"
                | "eprintln"
                | "panic"
                | "dbg"
                | "vec"
                | "matches"
                | "ensure"
                | "bail"
                | "anyhow"
        );
        // `stringify!` turns its tokens into text, and a `macro_rules!` body is patterns.
        let other = self.every_macro && !matches!(name, "stringify" | "macro_rules");
        if name == "matches" {
            if let Ok((expr, pat, guard)) = mac.parse_body_with(
                |input: syn::parse::ParseStream<'_>| -> syn::Result<(Expr, Pat, Option<Expr>)> {
                    let expr: Expr = input.parse()?;
                    let _: Token![,] = input.parse()?;
                    let pat = Pat::parse_multi_with_leading_vert(input)?;
                    let guard = if input.peek(Token![if]) {
                        let _: Token![if] = input.parse()?;
                        Some(input.parse::<Expr>()?)
                    } else {
                        None
                    };
                    let _ = input.parse::<Option<Token![,]>>();
                    if !input.is_empty() {
                        return Err(input.error("unexpected trailing tokens in matches!"));
                    }
                    Ok((expr, pat, guard))
                },
            ) {
                self.visit_expr(&expr);
                let expr_ty = self.expr_type(&expr);
                self.push_scope();
                self.visit_pat(&pat);
                self.bind_refutable_with(&pat, expr_ty);
                if let Some(guard) = &guard {
                    self.visit_expr(guard);
                }
                self.pop_scope();
            }
            return;
        }
        if standard || other {
            if let Ok(expressions) =
                mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            {
                for expression in &expressions {
                    match expression {
                        // A field such as `info!(value = 3)` names no item.
                        Expr::Assign(field) if !standard => self.visit_expr(&field.right),
                        _ => self.visit_expr(expression),
                    }
                }
            } else if name == "vec"
                && let Ok((elem, count)) = mac.parse_body_with(
                    |input: syn::parse::ParseStream<'_>| -> syn::Result<(Expr, Expr)> {
                        let elem: Expr = input.parse()?;
                        let _: Token![;] = input.parse()?;
                        let count: Expr = input.parse()?;
                        if !input.is_empty() {
                            return Err(input.error("unexpected trailing tokens in vec!"));
                        }
                        Ok((elem, count))
                    },
                )
            {
                self.visit_expr(&elem);
                self.visit_expr(&count);
            }
        }
    }
}

fn raw_ident_str<'a>(ident: &syn::Ident, scratch: &'a mut String) -> &'a str {
    scratch.clear();
    let _ = write!(scratch, "{ident}");
    scratch.as_str()
}

fn ident_str<'a>(ident: &syn::Ident, scratch: &'a mut String) -> &'a str {
    let raw = raw_ident_str(ident, scratch);
    raw.strip_prefix("r#").unwrap_or(raw)
}

fn identifier(ident: &syn::Ident) -> String {
    let mut name = ident.to_string();
    if name.starts_with("r#") {
        name.drain(..2);
    }
    name
}

fn path_parts(path: &syn::Path) -> Vec<String> {
    path.segments
        .iter()
        .map(|segment| identifier(&segment.ident))
        .collect()
}

fn type_path(ty: &Type) -> Option<Vec<String>> {
    match ty {
        Type::Path(path) if path.qself.is_none() => Some(path_parts(&path.path)),
        Type::Reference(reference) => type_path(&reference.elem),
        Type::Paren(paren) => type_path(&paren.elem),
        _ => None,
    }
}

fn tail_expr_without_bindings(block: &syn::Block) -> Option<&Expr> {
    let (last, init) = block.stmts.split_last()?;
    let syn::Stmt::Expr(tail, None) = last else {
        return None;
    };
    if init
        .iter()
        .any(|stmt| !matches!(stmt, syn::Stmt::Expr(_, Some(_))))
    {
        return None;
    }
    Some(tail)
}

fn expr_diverges(expr: &Expr) -> bool {
    match expr {
        Expr::Return(_) | Expr::Break(_) | Expr::Continue(_) => true,
        Expr::Block(block) if block.label.is_none() => block_diverges(&block.block),
        Expr::Unsafe(block) => block_diverges(&block.block),
        Expr::Macro(mac) => mac.mac.path.segments.last().is_some_and(|seg| {
            let name = seg.ident.to_string();
            matches!(
                name.as_str(),
                "panic" | "unreachable" | "todo" | "unimplemented" | "bail"
            )
        }),
        _ => false,
    }
}

fn block_diverges(block: &syn::Block) -> bool {
    matches!(
        block.stmts.last(),
        Some(syn::Stmt::Expr(expr, _)) if expr_diverges(expr)
    )
}

fn contains_expr_let(expr: &Expr) -> bool {
    match expr {
        Expr::Let(_) => true,
        Expr::Binary(bin) => contains_expr_let(&bin.left) || contains_expr_let(&bin.right),
        Expr::Paren(paren) => contains_expr_let(&paren.expr),
        Expr::Group(group) => contains_expr_let(&group.expr),
        _ => false,
    }
}

fn is_some_or_ok_path(path: &syn::Path) -> bool {
    let mut parts = path.segments.iter().map(|s| s.ident.to_string());
    match path.segments.len() {
        1 => matches!(parts.next().as_deref(), Some("Some" | "Ok")),
        2 => matches!(
            (parts.next().as_deref(), parts.next().as_deref()),
            (Some("Option"), Some("Some")) | (Some("Result"), Some("Ok"))
        ),
        4 => matches!(
            (
                parts.next().as_deref(),
                parts.next().as_deref(),
                parts.next().as_deref(),
                parts.next().as_deref(),
            ),
            (
                Some("std" | "core"),
                Some("option"),
                Some("Option"),
                Some("Some")
            ) | (
                Some("std" | "core"),
                Some("result"),
                Some("Result"),
                Some("Ok")
            )
        ),
        _ => false,
    }
}

fn expr_str_lit(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Str(s) => Some(s.value()),
            _ => None,
        },
        Expr::Paren(p) => expr_str_lit(&p.expr),
        Expr::Group(g) => expr_str_lit(&g.expr),
        _ => None,
    }
}

fn parse_rust_route_attr(
    tokens: proc_macro2::TokenStream,
    direct_method: Option<HttpMethod>,
) -> syn::Result<(String, Vec<HttpMethod>)> {
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| {
            let path: syn::LitStr = input.parse()?;
            let mut methods = Vec::new();
            if let Some(m) = direct_method {
                methods.push(m);
            }
            while !input.is_empty() {
                if input.peek(Token![,]) {
                    let _: Token![,] = input.parse()?;
                    continue;
                }
                if input.peek(syn::Ident) {
                    let key: syn::Ident = input.parse()?;
                    if key == "method" && input.peek(Token![=]) {
                        let _: Token![=] = input.parse()?;
                        if let Ok(lit) = input.parse::<syn::LitStr>()
                            && let Some(m) = HttpMethod::parse(&lit.value())
                        {
                            methods.push(m);
                        }
                        continue;
                    }
                }
                let _: proc_macro2::TokenTree = input.parse()?;
            }
            Ok((path.value(), methods))
        },
        tokens,
    )
}

fn extract_axum_handlers(expr: &Expr, out: &mut Vec<(Option<HttpMethod>, Vec<String>)>) {
    match expr {
        Expr::Paren(p) => extract_axum_handlers(&p.expr, out),
        Expr::Group(g) => extract_axum_handlers(&g.expr, out),
        Expr::Call(call) => {
            if let Expr::Path(func) = call.func.as_ref()
                && func.qself.is_none()
                && let Some(last) = func.path.segments.last()
                && let Some(arg0) = call.args.first()
            {
                let name = identifier(&last.ident);
                let method = if name == "any" {
                    Some(None)
                } else {
                    HttpMethod::parse(&name).map(Some)
                };
                if let Some(method) = method
                    && let Some(handler) = axum_handler_path(arg0)
                {
                    out.push((method, handler));
                }
            }
        }
        Expr::MethodCall(call) => {
            extract_axum_handlers(&call.receiver, out);
            let name = identifier(&call.method);
            let method = if name == "any" {
                Some(None)
            } else {
                HttpMethod::parse(&name).map(Some)
            };
            if let Some(method) = method
                && let Some(arg0) = call.args.first()
                && let Some(handler) = axum_handler_path(arg0)
            {
                out.push((method, handler));
            }
        }
        _ => {}
    }
}

fn axum_handler_path(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Path(path) if path.qself.is_none() => Some(path_parts(&path.path)),
        Expr::Paren(p) => axum_handler_path(&p.expr),
        Expr::Group(g) => axum_handler_path(&g.expr),
        _ => None,
    }
}

fn is_test(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().segments.last().is_some_and(|segment| {
            segment.ident == "test" || segment.ident == "rstest" || segment.ident == "test_case"
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_macros_unions_trait_aliases_and_associated_items() {
        let src = concat!(
            "#[macro_export]\n",
            "macro_rules! check {\n",
            "    ($e:expr) => { assert!($e) };\n",
            "}\n\n",
            "some_item_macro!(ignored);\n\n",
            "pub union Payload {\n",
            "    pub int_val: i64,\n",
            "    pub float_val: f64,\n",
            "}\n\n",
            "pub trait SendSync = Send + Sync;\n\n",
            "pub trait Service {\n",
            "    type Output;\n",
            "    const VERSION: u32 = 1;\n",
            "    fn run(&self) -> Self::Output;\n",
            "}\n\n",
            "pub struct Worker;\n\n",
            "impl Service for Worker {\n",
            "    type Output = String;\n",
            "    const VERSION: u32 = 2;\n",
            "    fn run(&self) -> Self::Output {\n",
            "        String::new()\n",
            "    }\n",
            "}\n\n",
            "impl Worker {\n",
            "    pub const LIMIT: usize = 64;\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();
        let found: Vec<_> = syntax
            .symbols
            .iter()
            .map(|s| (s.kind.as_str(), s.path.join("::")))
            .collect();
        assert_eq!(
            found,
            [
                ("macro", "check".into()),
                ("union", "Payload".into()),
                ("trait alias", "SendSync".into()),
                ("trait", "Service".into()),
                ("associated type", "Service::Output".into()),
                ("associated constant", "Service::VERSION".into()),
                ("method", "Service::run".into()),
                ("struct", "Worker".into()),
                ("associated type", "Worker::Output".into()),
                ("associated constant", "Worker::VERSION".into()),
                ("method", "Worker::run".into()),
                ("associated constant", "Worker::LIMIT".into()),
            ]
        );
        assert!(
            src[syntax.symbols[0].bytes.clone()].starts_with("#[macro_export]\nmacro_rules! check")
        );
        assert!(src[syntax.symbols[0].bytes.clone()].ends_with('}'));
        assert_eq!(
            &src[syntax.symbols[2].bytes.clone()],
            "pub trait SendSync = Send + Sync;"
        );
        assert_eq!(
            &src[syntax.symbols[11].bytes.clone()],
            "pub const LIMIT: usize = 64;"
        );
    }

    #[test]
    fn extracts_async_const_impl_trait_self_resolution_and_cfg_test_items() {
        let src = concat!(
            "use std::collections::{BTreeMap, HashMap as Map};\n\n",
            "macro_rules! make_const {\n",
            "    ($name:ident, $val:expr) => { pub const $name: usize = $val; };\n",
            "}\n\n",
            "pub trait Runner {\n",
            "    fn start(&self);\n",
            "}\n\n",
            "pub struct Job;\n\n",
            "impl Job {\n",
            "    pub const fn max_attempts() -> usize { 3 }\n",
            "    pub async fn run_once(&self) -> usize {\n",
            "        let r#type = Self::max_attempts();\n",
            "        let local_copy = r#type;\n",
            "        local_copy\n",
            "    }\n",
            "}\n\n",
            "impl Runner for Job {\n",
            "    fn start(&self) {\n",
            "        let _ = Self::max_attempts();\n",
            "    }\n",
            "}\n\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    fn helper() -> usize { 1 }\n",
            "    #[test]\n",
            "    fn sync_test() { assert_eq!(helper(), 1); }\n",
            "    #[tokio::test]\n",
            "    async fn async_test() { assert_eq!(super::Job::max_attempts(), 3); }\n",
            "    #[rstest]\n",
            "    fn param_test() {}\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();
        let found: Vec<_> = syntax
            .symbols
            .iter()
            .map(|s| (s.kind.as_str(), s.path.join("::"), s.test))
            .collect();
        assert_eq!(
            found,
            [
                ("macro", "make_const".into(), false),
                ("trait", "Runner".into(), false),
                ("method", "Runner::start".into(), false),
                ("struct", "Job".into(), false),
                ("method", "Job::max_attempts".into(), false),
                ("method", "Job::run_once".into(), false),
                ("method", "Job::start".into(), false),
                ("module", "tests".into(), false),
                ("function", "tests::helper".into(), false),
                ("function", "tests::sync_test".into(), true),
                ("function", "tests::async_test".into(), true),
                ("function", "tests::param_test".into(), true),
            ]
        );
        // `impl Runner for Job` records a reference to `Runner`, and `Self::max_attempts()`
        // resolves to `Job::max_attempts` while local variables (`r#type`, `local_copy`) are skipped.
        assert!(
            syntax
                .references
                .iter()
                .any(|r| r.kind == Kind::Reference && r.path == ["Runner"])
        );
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Call && r.path == ["Job", "max_attempts"])
                .count(),
            2
        );
        assert!(
            !syntax
                .references
                .iter()
                .any(|r| r.path == ["type"] || r.path == ["local_copy"])
        );
        // Grouped `use` expands cleanly with alias preserved.
        assert_eq!(syntax.imports.len(), 2);
        assert_eq!(syntax.imports[0].path, ["std", "collections", "BTreeMap"]);
        assert_eq!(syntax.imports[1].alias.as_deref(), Some("Map"));
        assert_eq!(syntax.imports[1].path, ["std", "collections", "HashMap"]);
        // `#[cfg(test)] mod tests` byte span begins at the attribute for outline test-module folding.
        let tests_mod = &syntax.symbols[7];
        assert!(src[tests_mod.bytes.clone()].starts_with("#[cfg(test)]\nmod tests"));
    }

    #[test]
    fn nested_items_do_not_inherit_enclosing_function_locals() {
        let src = concat!(
            "fn helper() {}\n",
            "fn outer() {\n",
            "    let helper = 1;\n",
            "    fn inner() { helper(); }\n",
            "    let _ = helper;\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();
        let inner_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "inner")
            .unwrap();
        let calls: Vec<_> = syntax
            .references
            .iter()
            .filter(|r| r.path == ["helper"])
            .map(|r| (r.from, r.kind))
            .collect();
        assert_eq!(calls, [(Some(inner_idx), Kind::Call)]);
    }

    #[test]
    fn bindings_of_closures_loops_arms_and_if_let_are_not_references() {
        let src = concat!(
            "fn text() -> u8 { 0 }\n",
            "fn outer(items: Vec<u8>, value: Option<u8>) {\n",
            "    items.iter().map(|text| text + 1).count();\n",
            "    items.iter().map(|text: u8| text).count();\n",
            "    for text in items.iter() { let _ = text; }\n",
            "    match value { Some(text) => { let _ = text; } None => {} }\n",
            "    if let Some(text) = value { let _ = text; }\n",
            "    while let Some(text) = value { let _ = text; break; }\n",
            "    assert!(items.iter().any(|text| *text == 2));\n",
            "    let after = text();\n",
            "    let limit = match 1u8 { LIMIT => LIMIT, _ => 0 };\n",
            "    items.iter().map(|w: &Box<Widget>| w.launch()).count();\n",
            "    let N = 3; let _ = N;\n",
            "}\n",
            "const LIMIT: u8 = 1;\n",
            "fn twice(N: u8) -> u8 { N * 2 }\n",
            "struct N;\n",
        );
        let syntax = parse(src).unwrap();
        let lines: Vec<usize> = syntax
            .references
            .iter()
            .filter(|r| r.path == ["text"])
            .map(|r| r.line)
            .collect();
        // Only the call after every binding's scope ended links to `text`.
        assert_eq!(lines, [10]);
        let constant: Vec<usize> = syntax
            .references
            .iter()
            .filter(|r| r.path == ["LIMIT"])
            .map(|r| r.line)
            .collect();
        assert_eq!(constant, [11]);
        // A typed closure parameter keeps its receiver untyped, as `Box` would
        // otherwise hide `Widget::launch`.
        let launch: Vec<_> = syntax
            .references
            .iter()
            .filter(|r| r.path.last().is_some_and(|name| name == "launch"))
            .map(|r| (r.path.clone(), r.inferred_receiver))
            .collect();
        assert_eq!(launch, [(vec!["launch".to_owned()], true)]);
        // `let` and parameters bind even an uppercase name.
        let shadowed: Vec<usize> = syntax
            .references
            .iter()
            .filter(|r| r.path == ["N"])
            .map(|r| r.line)
            .collect();
        assert!(shadowed.is_empty(), "{shadowed:?}");
    }

    #[test]
    fn extracts_references_inside_ensure_bail_anyhow_vec_repeat_and_matches() {
        let src = concat!(
            "fn helper() -> i32 { 1 }\n",
            "fn guard_fn() -> bool { true }\n",
            "const COUNT: usize = 3;\n",
            "enum Status { Ok, Err }\n",
            "fn check(s: Status) -> Result<(), String> {\n",
            "    let _v = vec![helper(); COUNT];\n",
            "    let _m = matches!(s, Status::Ok if guard_fn());\n",
            "    let _shadowed = matches!(Some(1), Some(helper) if helper > 0);\n",
            "    ensure!(helper() > 0, \"bad\");\n",
            "    if false { bail!(\"{}\", helper()); }\n",
            "    let _e = anyhow!(\"{}\", helper());\n",
            "    Ok(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();
        let helper_calls = syntax
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call && r.path == ["helper"])
            .count();
        assert_eq!(
            helper_calls, 4,
            "expected helper() in vec repeat, ensure!, bail!, anyhow!: {:?}",
            syntax.references
        );
        assert!(
            syntax
                .references
                .iter()
                .any(|r| r.path == ["COUNT"] && r.kind == Kind::Reference),
            "expected COUNT in vec repeat: {:?}",
            syntax.references
        );
        assert!(
            syntax
                .references
                .iter()
                .any(|r| r.path == ["guard_fn"] && r.kind == Kind::Call),
            "expected guard_fn() in matches! guard: {:?}",
            syntax.references
        );
        assert!(
            !syntax
                .references
                .iter()
                .any(|r| r.path == ["helper"] && r.kind == Kind::Reference),
            "pattern-bound `helper` in matches! guard must stay shadowed: {:?}",
            syntax.references
        );
    }

    #[test]
    fn extracts_return_types_struct_fields_and_deferred_receiver_chains() {
        let src = concat!(
            "pub struct T;\n",
            "pub struct Inner;\n",
            "pub struct Holder<T> {\n",
            "    pub inner: Inner,\n",
            "    pub generic: T,\n",
            "    pub maybe: Option<Inner>,\n",
            "}\n",
            "pub struct Newtype(pub Inner);\n",
            "pub type Alias = Inner;\n",
            "impl<T> Holder<T> {\n",
            "    pub fn new(generic: T) -> Self { Self { inner: Inner, generic, maybe: None } }\n",
            "    pub async fn load() -> Result<Self, ()> { Err(()) }\n",
            "    pub fn generic_ref(&self) -> &T { &self.generic }\n",
            "    pub fn work(&self) {\n",
            "        self.inner.ping();\n",
            "        self.maybe.as_ref().unwrap().ping();\n",
            "    }\n",
            "}\n",
            "fn make() -> Option<Inner> { Some(Inner) }\n",
            "fn use_all() -> Result<(), ()> {\n",
            "    let a = Holder::load().await?;\n",
            "    a.work();\n",
            "    let Some(b) = make() else { return Ok(()) };\n",
            "    b.ping();\n",
            "    let make = || 1;\n",
            "    let c = make();\n",
            "    c.ping();\n",
            "    Ok(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        // Struct fields include `inner`, `maybe` (wrap=1), and tuple field `0`,
        // while generic type parameter `T` on `Holder<T>` is filtered out.
        let holder_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "Holder")
            .unwrap();
        let holder_fields: Vec<_> = syntax
            .fields
            .iter()
            .filter(|f| f.owner == holder_idx)
            .map(|f| (f.name.as_str(), f.ty.path.join("::"), f.ty.wrap))
            .collect();
        assert_eq!(
            holder_fields,
            [("inner", "Inner".into(), 0), ("maybe", "Inner".into(), 1),]
        );
        let newtype_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "Newtype")
            .unwrap();
        assert!(
            syntax
                .fields
                .iter()
                .any(|f| f.owner == newtype_idx && f.name == "0" && f.ty.path == ["Inner"])
        );

        // Return types capture `Self` expansion, `async` + `Result` wrapping,
        // and omit generic `-> &T` so it cannot collide with `struct T`.
        let sym_ty = |qualified: &str| {
            let idx = syntax
                .symbols
                .iter()
                .position(|s| s.path.join("::") == qualified)
                .unwrap();
            syntax
                .symbol_types
                .iter()
                .find(|st| st.symbol == idx)
                .map(|st| &st.ty)
        };
        assert_eq!(
            sym_ty("Holder::new"),
            Some(&TypeRef {
                path: vec!["Holder".into()],
                wrap: 0,
                is_async: false,
            })
        );
        assert_eq!(
            sym_ty("Holder::load"),
            Some(&TypeRef {
                path: vec!["Holder".into()],
                wrap: 1,
                is_async: true,
            })
        );
        assert_eq!(sym_ty("Holder::generic_ref"), None);
        assert_eq!(
            sym_ty("Alias"),
            Some(&TypeRef {
                path: vec!["Inner".into()],
                wrap: 0,
                is_async: false,
            })
        );

        // `a.work()` records `[Call(Holder::load), Await, Unwrap]`,
        // `b.ping()` records `[Call(make), Unwrap]`, and shadowed closure `c = make()`
        // produces NO receiver chain pointing at top-level `make`.
        let receiver_for = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax.receivers.iter().find(|rc| rc.reference == ref_idx)
        };
        let work_chain = receiver_for(22, "work").unwrap();
        assert_eq!(
            work_chain.root,
            ReceiverRoot::Call(vec!["Holder".into(), "load".into()])
        );
        assert_eq!(
            work_chain.steps,
            [ReceiverStep::Await, ReceiverStep::Unwrap]
        );
        let b_chain = receiver_for(24, "ping").unwrap();
        assert_eq!(b_chain.root, ReceiverRoot::Call(vec!["make".into()]));
        assert_eq!(b_chain.steps, [ReceiverStep::Unwrap]);
        assert!(receiver_for(27, "ping").is_none());
    }

    #[test]
    fn extracts_axum_actix_and_rocket_http_routes_and_normalizes_templates() {
        assert_eq!(
            normalize_route_template("/api/orders/").as_deref(),
            Some("/api/orders")
        );
        assert_eq!(
            normalize_route_template("/api/orders/${id}?expand=1#top").as_deref(),
            Some("/api/orders/:param")
        );
        assert_eq!(
            normalize_route_template("/api/orders/{order_id}/items/<int:item_id>").as_deref(),
            Some("/api/orders/:param/items/:param")
        );
        assert_eq!(
            normalize_route_template("/api/orders/[...slug]").as_deref(),
            Some("/api/orders/:param")
        );
        assert_eq!(normalize_route_template("//cdn.example.com/a"), None);
        assert_eq!(normalize_route_template("relative/path"), None);

        let src = concat!(
            "#[actix_web::get(\"/api/orders/{id}\")]\n",
            "async fn get_order() {}\n",
            "#[rocket::post(\"/api/orders/<id>/cancel\")]\n",
            "async fn cancel_order() {}\n",
            "#[route(\"/api/orders\", method = \"DELETE\")]\n",
            "async fn purge_orders() {}\n",
            "fn router() {\n",
            "    let _app = Router::new()\n",
            "        .route(\"/api/orders\", get(list_orders).post(handlers::create_order))\n",
            "        .nest(\"/api/v2\", Router::new().route(\"/items/:id\", delete(handlers::del_item)));\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();
        assert_eq!(
            syntax.routes,
            vec![
                RustRoute {
                    method: Some(HttpMethod::Get),
                    path: "/api/orders/:param".into(),
                    handler: RouteHandler::Symbol(0),
                },
                RustRoute {
                    method: Some(HttpMethod::Post),
                    path: "/api/orders/:param/cancel".into(),
                    handler: RouteHandler::Symbol(1),
                },
                RustRoute {
                    method: Some(HttpMethod::Delete),
                    path: "/api/orders".into(),
                    handler: RouteHandler::Symbol(2),
                },
                RustRoute {
                    method: Some(HttpMethod::Get),
                    path: "/api/orders".into(),
                    handler: RouteHandler::Path {
                        module: Vec::new(),
                        from: Some(3),
                        path: vec!["list_orders".into()],
                    },
                },
                RustRoute {
                    method: Some(HttpMethod::Post),
                    path: "/api/orders".into(),
                    handler: RouteHandler::Path {
                        module: Vec::new(),
                        from: Some(3),
                        path: vec!["handlers".into(), "create_order".into()],
                    },
                },
                RustRoute {
                    method: Some(HttpMethod::Delete),
                    path: "/api/v2/items/:param".into(),
                    handler: RouteHandler::Path {
                        module: Vec::new(),
                        from: Some(3),
                        path: vec!["handlers".into(), "del_item".into()],
                    },
                },
            ]
        );
    }
}
