use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use proc_macro2::Span;
use serde::{Deserialize, Serialize};
use syn::ext::IdentExt as _;
use syn::parse::discouraged::Speculative as _;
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

/// Maximum wrapper layers tracked in one `TypeRef` or `EvalType`.
pub const MAX_WRAPPERS: usize = 6;

/// Maximum trait bounds tracked on one `TypeRef` (e.g. `T: A + B` or `impl A + B`).
pub const MAX_TRAIT_BOUNDS: usize = 8;

/// Outer-to-inner wrapper kind around a concrete Rust type.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Wrapper {
    /// `Option<T>`, `Result<T, E>`, `LockResult<T>`, `TryLockResult<T>`.
    Fallible,
    /// `Box<T>` (auto-Deref; checks workspace `Box::*` impls first).
    Box,
    /// `Arc<T>` (auto-Deref; checks workspace `Arc::*` impls first).
    Arc,
    /// `Rc<T>` (auto-Deref; checks workspace `Rc::*` impls first).
    Rc,
    /// `Pin<T>` (auto-Deref; checks workspace `Pin::*` impls first).
    Pin,
    /// `Cow<'_, T>` (auto-Deref; checks workspace `Cow::*` impls first).
    Cow,
    /// `ManuallyDrop<T>` (auto-Deref; checks workspace `ManuallyDrop::*` impls first).
    ManuallyDrop,
    /// Auto-Deref guard and lazy wrappers: `MutexGuard`, `RwLockReadGuard`,
    /// `RwLockWriteGuard`, `OwnedMutexGuard`, `OwnedRwLockReadGuard`,
    /// `OwnedRwLockWriteGuard`, `MappedMutexGuard`, `MappedRwLockReadGuard`,
    /// `MappedRwLockWriteGuard`, `Ref`, `RefMut`, `LazyCell`, `LazyLock`.
    Guard,
    /// `Mutex<T>` (default/std; upgraded in `Resolver` if imported from `parking_lot` or `tokio`).
    Mutex,
    /// `parking_lot::Mutex<T>` (`.lock()` returns `Guard` directly).
    DirectMutex,
    /// `tokio::sync::Mutex<T>` (`.lock()` returns `async Guard`).
    AsyncMutex,
    /// `RwLock<T>` (default/std; upgraded in `Resolver` if imported from `parking_lot` or `tokio`).
    RwLock,
    /// `parking_lot::RwLock<T>` (`.read()`/`.write()` return `Guard` directly).
    DirectRwLock,
    /// `tokio::sync::RwLock<T>` (`.read()`/`.write()` return `async Guard`).
    AsyncRwLock,
    /// Output of `.lock()`/`.read()`/`.write()` on std or unqualified `Mutex`/`RwLock`:
    /// never auto-Derefs directly; unwraps to `Guard` via `Result` methods, `?`,
    /// `Ok(g)`, or `.await`.
    LockPending,
    /// `PoisonError<T>`, `TryLockError<T>`: unwraps via `.into_inner()`/`.get_ref()`/`.get_mut()`.
    PoisonError,
    /// `RefCell<T>`: `.borrow()`/`.borrow_mut()` -> `Guard`; `.try_borrow*()` -> `[Fallible, Guard]`.
    RefCell,
    /// `Cell<T>`, `UnsafeCell<T>`, `NonNull<T>`: `.get()`/`.get_mut()`/`.into_inner()`/`.as_ref()`/`.as_mut()`.
    Cell,
    /// `OnceCell<T>`, `OnceLock<T>`: `.get()`/`.get_mut()` -> `Fallible`; `.get_or_init()` -> inner.
    OnceCell,
    /// Sequential collection: `Vec<T>`, `VecDeque<T>`, `LinkedList<T>`, `BinaryHeap<T>`,
    /// `[T; N]`, `&[T]`, `&mut [T]`.
    Collection,
    /// Set collection: `HashSet<T>`, `BTreeSet<T>`, `IndexSet<T>`.
    Set,
    /// Map collection: `HashMap<K, V>`, `BTreeMap<K, V>`, `IndexMap<K, V>`.
    Map,
    /// Map entry: `Entry<'_, K, V>`.
    MapEntry,
    /// Iterator yielding `T`.
    Iter,
    /// Iterator yielding `(K, V)` from `Map::iter()`/`iter_mut()`/`into_iter()`.
    MapIter,
    /// Iterator yielding `(usize, T)` from `Iterator::enumerate()`.
    EnumerateIter,
    /// A `(K, V)` pair inside another wrapper (e.g. `Option<(&K, &V)>`).
    MapPair,
}

impl Wrapper {
    pub const fn is_auto_deref(self) -> bool {
        matches!(
            self,
            Self::Box
                | Self::Arc
                | Self::Rc
                | Self::Pin
                | Self::Cow
                | Self::ManuallyDrop
                | Self::Guard
        )
    }

    pub const fn outer_type_name(self) -> Option<&'static str> {
        match self {
            Self::Box => Some("Box"),
            Self::Arc => Some("Arc"),
            Self::Rc => Some("Rc"),
            Self::Pin => Some("Pin"),
            Self::Cow => Some("Cow"),
            Self::ManuallyDrop => Some("ManuallyDrop"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TypeRef {
    pub path: Vec<String>,
    #[serde(default)]
    pub wrappers: Vec<Wrapper>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<Box<TypeRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<Box<TypeRef>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<Vec<String>>,
    #[serde(default)]
    pub is_async: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SymbolType {
    pub symbol: usize,
    pub module_len: usize,
    pub ty: TypeRef,
}

/// Generic pass-through function whose return type wraps/unwraps the same
/// generic type parameter `T` as its first parameter, e.g.
/// `fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T>`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GenericPassthrough {
    pub symbol: usize,
    pub param_wrappers: Vec<Wrapper>,
    pub return_wrappers: Vec<Wrapper>,
    #[serde(default)]
    pub is_async: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub owner: usize,
    pub name: String,
    pub ty: TypeRef,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReceiverExpr {
    pub root: ReceiverRoot,
    pub steps: Vec<ReceiverStep>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReceiverRoot {
    Type(TypeRef),
    Call(Vec<String>),
    CallWithArg {
        path: Vec<String>,
        arg: Box<ReceiverExpr>,
    },
    Value(Vec<String>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReceiverStep {
    Unwrap,
    UnwrapErr,
    Await,
    Deref,
    Index,
    IterElem,
    ClosureItem,
    TupleField(u8),
    Wrap(Wrapper),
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
            b'\\' if brace_depth == 0 => return None,
            b'\n' | b'\r' | b'\t' => return None,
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

/// Recorded Rust `impl TraitPath for TargetType` block, keeping trait impl
/// methods distinct from inherent `impl TargetType` methods.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TraitImpl {
    pub module: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<usize>,
    pub trait_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_path: Vec<String>,
    pub methods: Vec<usize>,
}

/// Recorded supertrait relationship `trait Sub: Super`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TraitSupertrait {
    pub trait_symbol: usize,
    pub supertrait_path: Vec<String>,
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
    pub passthroughs: Vec<GenericPassthrough>,
    #[serde(default)]
    pub routes: Vec<RustRoute>,
    #[serde(default)]
    pub trait_impls: Vec<TraitImpl>,
    #[serde(default)]
    pub trait_supertraits: Vec<TraitSupertrait>,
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
            passthroughs: Vec::new(),
            routes: Vec::new(),
            trait_impls: Vec::new(),
            trait_supertraits: Vec::new(),
        },
        locals: Vec::with_capacity(32),
        scope_starts: Vec::with_capacity(16),
        scratch: String::with_capacity(64),
        every_macro,
        ..Extractor::default()
    };
    visitor.pre_scan_items(&file.items);
    visitor.visit_file(&file);
    visitor.finalize_routes();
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
const MAX_CHAIN_STEPS: usize = 16;

/// Cap on nested `ReceiverRoot::CallWithArg` argument chains.
const MAX_CALL_ARG_DEPTH: u8 = 2;

/// Cap on tuple arity tracked for destructuring and `.0`/`.1` access.
const MAX_TUPLE_ARITY: usize = 8;

/// Cap on nested tuple type depth tracked locally.
const MAX_TUPLE_DEPTH: u8 = 4;

/// Cap on recursive block tail type extraction depth.
const MAX_BLOCK_TYPE_DEPTH: u8 = 4;

/// Maximum type-alias hops followed during same-file scrutinee disambiguation.
const MAX_LOCAL_ALIAS_HOPS: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalType {
    /// Concrete type path with no wrappers, resolved directly without a chain.
    Direct(Vec<String>),
    /// Deferred receiver chain evaluated against whole-workspace facts.
    Chain {
        root: ReceiverRoot,
        steps: Vec<ReceiverStep>,
    },
    /// Local tuple of positional element types (never serialized).
    Tuple(Vec<Option<LocalType>>),
    /// Fallible tuple of positional element types, e.g. `tokio::try_join!` (never serialized).
    FallibleTuple(Vec<Option<LocalType>>),
    /// Future expression such as `async { ... }` or `tokio::spawn(...)` (never serialized).
    Async {
        output: Box<LocalType>,
        /// `true` for `tokio::spawn` / `spawn_blocking` `JoinHandle<T>`, where
        /// `.await` yields `Result<T, JoinError>`.
        fallible: bool,
    },
}

impl LocalType {
    fn into_expr(self) -> Option<ReceiverExpr> {
        match self {
            Self::Direct(path) => Some(ReceiverExpr {
                root: ReceiverRoot::Type(TypeRef {
                    path,
                    wrappers: Vec::new(),
                    key: None,
                    err: None,
                    bounds: Vec::new(),
                    is_async: false,
                }),
                steps: Vec::new(),
            }),
            Self::Chain { root, steps } => Some(ReceiverExpr { root, steps }),
            Self::Tuple(_) | Self::FallibleTuple(_) | Self::Async { .. } => None,
        }
    }

    fn with_step(self, step: ReceiverStep) -> Option<Self> {
        match self {
            Self::Direct(path) => Some(Self::Chain {
                root: ReceiverRoot::Type(TypeRef {
                    path,
                    wrappers: Vec::new(),
                    key: None,
                    err: None,
                    bounds: Vec::new(),
                    is_async: false,
                }),
                steps: vec![step],
            }),
            Self::Chain { root, mut steps } => {
                if steps.len() >= MAX_CHAIN_STEPS {
                    return None;
                }
                steps.push(step);
                Some(Self::Chain { root, steps })
            }
            Self::Tuple(_) | Self::FallibleTuple(_) | Self::Async { .. } => None,
        }
    }

    fn wrap_with(self, wrapper: Wrapper) -> Option<Self> {
        match self {
            Self::Direct(path) => Some(Self::Chain {
                root: ReceiverRoot::Type(TypeRef {
                    path,
                    wrappers: vec![wrapper],
                    key: None,
                    err: None,
                    bounds: Vec::new(),
                    is_async: false,
                }),
                steps: Vec::new(),
            }),
            Self::Chain {
                root: ReceiverRoot::Type(mut ty),
                steps,
            } if steps.is_empty() && !ty.is_async && ty.wrappers.len() < MAX_WRAPPERS => {
                ty.wrappers.insert(0, wrapper);
                Some(Self::Chain {
                    root: ReceiverRoot::Type(ty),
                    steps,
                })
            }
            Self::Tuple(_) | Self::FallibleTuple(_) | Self::Async { .. } => None,
            other => other.with_step(ReceiverStep::Wrap(wrapper)),
        }
    }

    fn from_type_ref(ty: TypeRef) -> Option<Self> {
        if ty.path.is_empty() && ty.key.is_none() && ty.err.is_none() && ty.bounds.is_empty() {
            return None;
        }
        if ty.wrappers.is_empty()
            && ty.key.is_none()
            && ty.err.is_none()
            && ty.bounds.is_empty()
            && !ty.is_async
        {
            Some(Self::Direct(ty.path))
        } else {
            Some(Self::Chain {
                root: ReceiverRoot::Type(ty),
                steps: Vec::new(),
            })
        }
    }

    fn await_once(self) -> Option<Self> {
        match self {
            Self::Async { output, fallible } => {
                if fallible {
                    match *output {
                        Self::Tuple(elems) => Some(Self::FallibleTuple(elems)),
                        other => other.wrap_with(Wrapper::Fallible),
                    }
                } else {
                    Some(*output)
                }
            }
            Self::Chain {
                root: ReceiverRoot::Type(mut ty),
                steps,
            } if steps.is_empty() && ty.is_async => {
                ty.is_async = false;
                Self::from_type_ref(ty)
            }
            Self::Tuple(_) | Self::FallibleTuple(_) => None,
            other => other.with_step(ReceiverStep::Await),
        }
    }

    fn unwrap_once(self) -> Option<Self> {
        match self {
            Self::FallibleTuple(elems) => Some(Self::Tuple(elems)),
            Self::Chain {
                root: ReceiverRoot::Type(mut ty),
                steps,
            } if steps.is_empty()
                && !ty.is_async
                && ty.wrappers.first().copied() == Some(Wrapper::Fallible) =>
            {
                ty.wrappers.remove(0);
                ty.err = None;
                Self::from_type_ref(ty)
            }
            Self::Chain { root, mut steps }
                if steps.last() == Some(&ReceiverStep::Wrap(Wrapper::Fallible)) =>
            {
                steps.pop();
                Some(Self::Chain { root, steps })
            }
            Self::Tuple(_) | Self::Async { .. } => None,
            other => other.with_step(ReceiverStep::Unwrap),
        }
    }

    fn unwrap_err_once(self) -> Option<Self> {
        match self {
            Self::Chain {
                root: ReceiverRoot::Type(ty),
                steps,
            } if steps.is_empty() && !ty.is_async => {
                let first_non_deref = ty.wrappers.iter().copied().find(|w| !w.is_auto_deref());
                match first_non_deref {
                    Some(Wrapper::Fallible) => ty.err.and_then(|err| Self::from_type_ref(*err)),
                    Some(Wrapper::LockPending) => Self::Chain {
                        root: ReceiverRoot::Type(ty),
                        steps,
                    }
                    .with_step(ReceiverStep::UnwrapErr),
                    _ => None,
                }
            }
            Self::Tuple(_) | Self::FallibleTuple(_) | Self::Async { .. } => None,
            other => other.with_step(ReceiverStep::UnwrapErr),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ReceiverRouteBase {
    Scope(String),
    Resource(String),
}

#[derive(Clone, Debug)]
struct DeferredMount {
    prefix: String,
    module: Vec<String>,
    target_path: Vec<String>,
    caller: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LocalStructInfo {
    named: HashMap<String, TypeRef>,
    unnamed: Vec<Option<TypeRef>>,
}

impl LocalStructInfo {
    fn field(&self, name: &str) -> Option<&TypeRef> {
        if let Some(ty) = self.named.get(name) {
            return Some(ty);
        }
        let idx: usize = name.parse().ok()?;
        self.unnamed.get(idx)?.as_ref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalVariantFields {
    Unit,
    Tuple(Vec<Option<TypeRef>>),
    Struct(HashMap<String, TypeRef>),
}

impl LocalVariantFields {
    fn field(&self, name: &str) -> Option<&TypeRef> {
        match self {
            Self::Struct(map) => map.get(name),
            Self::Tuple(elems) => {
                let idx: usize = name.parse().ok()?;
                elems.get(idx)?.as_ref()
            }
            Self::Unit => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LocalEnumInfo {
    variants: HashMap<String, LocalVariantFields>,
}

enum ResolvedStruct<'a> {
    SameModule(&'a LocalStructInfo),
    OtherModule(Vec<String>),
}

enum ResolvedVariant<'a> {
    SameModule(&'a LocalVariantFields),
    OtherModule(Vec<String>),
    Ambiguous,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum GenericMode {
    /// Ignore bare generic parameters (return types, aliases, constants).
    Filter,
    /// Substitute bounded generic parameters with their trait bounds, drop unbounded ones (fields).
    FieldBounds,
    /// Keep generic parameter path and attach its trait bounds (locals & parameters).
    KeepWithBounds,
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
    /// Flat stack of `(type_param, trait_path)` bounds in scope for the current item/fn.
    generic_bounds: Vec<(String, Vec<String>)>,
    /// Start index in `generic_bounds` visible to the current item.
    generic_bounds_floor: usize,
    /// Methods collected while inside a trait `impl Trait for Type` block (`None` for inherent impls).
    trait_impl_methods: Option<Vec<usize>>,
    /// Pre-scanned module-level structs keyed by `(module_path, name)`.
    /// `None` marks a conflicting duplicate definition (e.g. `#[cfg]` variants).
    local_structs: HashMap<(Vec<String>, String), Option<LocalStructInfo>>,
    /// Pre-scanned module-level enums keyed by `(module_path, name)`.
    local_enums: HashMap<(Vec<String>, String), Option<LocalEnumInfo>>,
    /// Pre-scanned module-level type aliases keyed by `(module_path, name)`.
    local_aliases: HashMap<(Vec<String>, String), Option<TypeRef>>,
    /// Pre-scanned module-level function & impl method return types keyed by
    /// `(module_path, owner_type_name, fn_or_method_name)`.
    local_returns: HashMap<(Vec<String>, Option<String>, String), Option<TypeRef>>,
    /// Pre-scanned module-level `thread_local!` static inner types keyed by
    /// `(module_path, name)` (for `.with(|c| ...)` / `.with_borrow(|c| ...)`).
    local_thread_locals: HashMap<(Vec<String>, String), Option<TypeRef>>,
    /// Function/block-scoped structs (lexically scoped to the enclosing block).
    block_structs: Vec<(String, LocalStructInfo)>,
    /// Function/block-scoped enums (lexically scoped to the enclosing block).
    block_enums: Vec<(String, LocalEnumInfo)>,
    /// Function/block-scoped `thread_local!` inner types.
    block_thread_locals: Vec<(String, TypeRef)>,
    /// Reusable buffer for allocation-free `Ident` formatting during lookups.
    scratch: String,
    /// Whether to read the body of any macro call, not only the standard ones.
    every_macro: bool,
    /// Whether the pattern being bound may fail to match, as in a `match` arm.
    refutable: bool,
    /// Enclosing Axum `.nest("/prefix", ...)` or Actix `web::scope("/prefix")` route prefixes.
    route_prefixes: Vec<String>,
    /// Scope-tracked local variables initialized to a Router/Scope/Resource that emitted routes.
    router_locals: Vec<(String, Vec<RustRoute>, Vec<usize>)>,
    router_local_starts: Vec<usize>,
    /// Scope-tracked local variables holding an Actix `web::scope(...)` or `web::resource(...)`.
    route_scope_locals: Vec<(String, ReceiverRouteBase)>,
    route_scope_local_starts: Vec<usize>,
    /// Route indices emitted per same-file function symbol.
    fn_route_indices: HashMap<usize, Vec<usize>>,
    /// Unique same-file function symbols keyed by `(module, name)`.
    local_fns: HashMap<(Vec<String>, String), Option<usize>>,
    /// Pre-scanned same-file `#[fixture]` / `#[rstest::fixture]` functions keyed by `(module, name)`.
    local_fixtures: HashSet<(Vec<String>, String)>,
    /// Pre-scanned module-level glob imports (`use prefix::*;`) keyed by `module`.
    local_use_globs: HashMap<Vec<String>, Vec<Vec<String>>>,
    /// Pre-scanned module-level named/aliased imports keyed by `(module, local_name)`.
    local_use_aliases: HashMap<(Vec<String>, String), Vec<Vec<String>>>,
    /// Deferred same-file mounts (`.nest`, `.merge`, `.service`, `.configure`, `.mount`).
    deferred_mounts: Vec<DeferredMount>,
    /// Indices in `syntax.routes` superseded by a prefixed mount/nest/merge.
    superseded_routes: Vec<bool>,
    /// Pre-scanned module-level `const NAME: &str = "..."` string literals for SQL calls.
    local_const_strs: HashMap<(Vec<String>, String), Option<String>>,
    /// Scope-tracked local bindings mapped to their immutable string literal (`None` if non-literal/mutable).
    local_str_lits: Vec<(String, Option<String>)>,
    local_str_lit_starts: Vec<usize>,
    /// Start index in `local_str_lits` visible to the current item.
    local_str_lits_floor: usize,
    /// Current nesting depth of `ReceiverRoot::CallWithArg` extraction.
    call_arg_depth: u8,
    /// Current nesting depth of `block_tail_type` extraction.
    block_type_depth: u8,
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

    fn push_generics_floor(&mut self) -> (usize, usize) {
        (
            std::mem::replace(&mut self.generics_floor, self.generics.len()),
            std::mem::replace(&mut self.generic_bounds_floor, self.generic_bounds.len()),
        )
    }

    fn pop_generics_floor(&mut self, saved: (usize, usize)) {
        self.generics_floor = saved.0;
        self.generic_bounds_floor = saved.1;
    }

    fn push_generics(&mut self, generics: &syn::Generics) {
        for param in &generics.params {
            if let syn::GenericParam::Type(ty) = param {
                let name = identifier(&ty.ident);
                self.generics.push(name.clone());
                for bound in &ty.bounds {
                    if let syn::TypeParamBound::Trait(tb) = bound
                        && matches!(tb.modifier, syn::TraitBoundModifier::None)
                        && !is_marker_trait_path(&tb.path)
                    {
                        self.generic_bounds
                            .push((name.clone(), path_parts(&tb.path)));
                    }
                }
            }
        }
        if let Some(where_clause) = &generics.where_clause {
            for predicate in &where_clause.predicates {
                if let syn::WherePredicate::Type(pred) = predicate
                    && let Type::Path(tp) = &pred.bounded_ty
                    && tp.qself.is_none()
                    && let Some(ident) = tp.path.get_ident()
                {
                    let name = identifier(ident);
                    if self.is_generic(&name) {
                        for bound in &pred.bounds {
                            if let syn::TypeParamBound::Trait(tb) = bound
                                && matches!(tb.modifier, syn::TraitBoundModifier::None)
                                && !is_marker_trait_path(&tb.path)
                            {
                                self.generic_bounds
                                    .push((name.clone(), path_parts(&tb.path)));
                            }
                        }
                    }
                }
            }
        }
    }

    fn with_generics(&mut self, generics: &syn::Generics, walk: impl FnOnce(&mut Self)) {
        let saved_generics = self.generics.len();
        let saved_bounds = self.generic_bounds.len();
        self.push_generics(generics);
        walk(self);
        self.generics.truncate(saved_generics);
        self.generic_bounds.truncate(saved_bounds);
    }

    fn with_generics_ret<R>(
        &mut self,
        generics: &syn::Generics,
        walk: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let saved_generics = self.generics.len();
        let saved_bounds = self.generic_bounds.len();
        self.push_generics(generics);
        let result = walk(self);
        self.generics.truncate(saved_generics);
        self.generic_bounds.truncate(saved_bounds);
        result
    }

    fn is_generic(&self, name: &str) -> bool {
        self.generics[self.generics_floor..]
            .iter()
            .any(|generic| generic == name)
    }

    fn bounds_for_generic(&self, name: &str) -> Vec<Vec<String>> {
        let mut custom = Vec::new();
        let mut common = Vec::new();
        for (param, path) in &self.generic_bounds[self.generic_bounds_floor..] {
            if param != name {
                continue;
            }
            if is_common_std_trait_path(path) {
                if !common.contains(path) {
                    common.push(path.clone());
                }
            } else if !custom.contains(path) {
                custom.push(path.clone());
            }
        }
        custom.extend(common);
        custom.truncate(MAX_TRAIT_BOUNDS);
        custom
    }

    fn extract_trait_bounds(
        &self,
        bounds: &Punctuated<syn::TypeParamBound, Token![+]>,
    ) -> Vec<Vec<String>> {
        let mut custom = Vec::new();
        let mut common = Vec::new();
        for bound in bounds {
            if let syn::TypeParamBound::Trait(tb) = bound
                && matches!(tb.modifier, syn::TraitBoundModifier::None)
                && !is_marker_trait_path(&tb.path)
            {
                let Some(path) = self.expand_self_path(&tb.path) else {
                    continue;
                };
                if is_common_std_trait_path(&path) {
                    if !common.contains(&path) {
                        common.push(path);
                    }
                } else if !custom.contains(&path) {
                    custom.push(path);
                }
            }
        }
        custom.extend(common);
        custom.truncate(MAX_TRAIT_BOUNDS);
        custom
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
        generic_mode: GenericMode,
        is_async: bool,
    ) -> Option<TypeRef> {
        self.extract_type_ref_with_flag(ty, generic_mode, is_async)
            .map(|(tr, _)| tr)
    }

    fn extract_type_ref_with_flag(
        &self,
        ty: &Type,
        generic_mode: GenericMode,
        is_async: bool,
    ) -> Option<(TypeRef, bool)> {
        self.extract_type_ref_inner(ty, generic_mode, is_async, true, true)
    }

    fn imports_from_crate(&self, krate: &str, name: &str) -> bool {
        self.syntax.imports.iter().any(|imp| {
            imp.module == self.module
                && imp.path.first().map(String::as_str) == Some(krate)
                && (imp.alias.as_deref() == Some(name)
                    || (imp.alias.is_none()
                        && (imp.path.last().map(String::as_str) == Some(krate)
                            || imp.path.last().map(String::as_str) == Some("task"))))
        })
    }

    fn is_tokio_join_handle_path(&self, path: &syn::Path) -> bool {
        let Some(last) = path.segments.last() else {
            return false;
        };
        if last.ident != "JoinHandle" {
            return false;
        }
        if path.segments.iter().any(|s| s.ident == "tokio") {
            return true;
        }
        path.segments.len() == 1 && self.imports_from_crate("tokio", "JoinHandle")
    }

    fn extract_type_ref_inner(
        &self,
        ty: &Type,
        generic_mode: GenericMode,
        is_async: bool,
        allow_key: bool,
        allow_err: bool,
    ) -> Option<(TypeRef, bool)> {
        let mut wrappers = Vec::new();
        let mut key = None;
        let mut err = None;
        let mut bounds = Vec::new();
        let mut from_trait_type = false;
        let mut is_async_out = is_async;
        let path = self.extract_type_inner(
            ty,
            generic_mode,
            &mut wrappers,
            &mut key,
            allow_key,
            &mut err,
            allow_err,
            &mut bounds,
            &mut from_trait_type,
            &mut is_async_out,
        )?;
        Some((
            TypeRef {
                path,
                wrappers,
                key,
                err,
                bounds,
                is_async: is_async_out,
            },
            from_trait_type,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_type_inner(
        &self,
        ty: &Type,
        generic_mode: GenericMode,
        wrappers: &mut Vec<Wrapper>,
        key_out: &mut Option<Box<TypeRef>>,
        allow_key: bool,
        err_out: &mut Option<Box<TypeRef>>,
        allow_err: bool,
        bounds_out: &mut Vec<Vec<String>>,
        from_trait_type: &mut bool,
        is_async_out: &mut bool,
    ) -> Option<Vec<String>> {
        match ty {
            Type::Reference(reference) => self.extract_type_inner(
                &reference.elem,
                generic_mode,
                wrappers,
                key_out,
                allow_key,
                err_out,
                allow_err,
                bounds_out,
                from_trait_type,
                is_async_out,
            ),
            Type::Paren(paren) => self.extract_type_inner(
                &paren.elem,
                generic_mode,
                wrappers,
                key_out,
                allow_key,
                err_out,
                allow_err,
                bounds_out,
                from_trait_type,
                is_async_out,
            ),
            Type::Group(group) => self.extract_type_inner(
                &group.elem,
                generic_mode,
                wrappers,
                key_out,
                allow_key,
                err_out,
                allow_err,
                bounds_out,
                from_trait_type,
                is_async_out,
            ),
            Type::Slice(slice) => {
                if wrappers.len() >= MAX_WRAPPERS {
                    return None;
                }
                wrappers.push(Wrapper::Collection);
                self.extract_type_inner(
                    &slice.elem,
                    generic_mode,
                    wrappers,
                    key_out,
                    allow_key,
                    err_out,
                    false,
                    bounds_out,
                    from_trait_type,
                    is_async_out,
                )
            }
            Type::Array(array) => {
                if wrappers.len() >= MAX_WRAPPERS {
                    return None;
                }
                wrappers.push(Wrapper::Collection);
                self.extract_type_inner(
                    &array.elem,
                    generic_mode,
                    wrappers,
                    key_out,
                    allow_key,
                    err_out,
                    false,
                    bounds_out,
                    from_trait_type,
                    is_async_out,
                )
            }
            Type::TraitObject(obj) => {
                if !*is_async_out
                    && wrappers
                        .iter()
                        .all(|w| matches!(w, Wrapper::Pin | Wrapper::Box))
                    && let Some(out_ty) = extract_future_output(&obj.bounds)
                {
                    wrappers.clear();
                    *is_async_out = true;
                    return self.extract_type_inner(
                        out_ty,
                        generic_mode,
                        wrappers,
                        key_out,
                        allow_key,
                        err_out,
                        allow_err,
                        bounds_out,
                        from_trait_type,
                        is_async_out,
                    );
                }
                let mut traits = self.extract_trait_bounds(&obj.bounds);
                if traits.is_empty() {
                    return None;
                }
                *from_trait_type = true;
                let first = traits.remove(0);
                for extra in traits {
                    if bounds_out.len() < MAX_TRAIT_BOUNDS && !bounds_out.contains(&extra) {
                        bounds_out.push(extra);
                    }
                }
                Some(first)
            }
            Type::ImplTrait(imp) => {
                if !*is_async_out
                    && wrappers
                        .iter()
                        .all(|w| matches!(w, Wrapper::Pin | Wrapper::Box))
                    && let Some(out_ty) = extract_future_output(&imp.bounds)
                {
                    wrappers.clear();
                    *is_async_out = true;
                    return self.extract_type_inner(
                        out_ty,
                        generic_mode,
                        wrappers,
                        key_out,
                        allow_key,
                        err_out,
                        allow_err,
                        bounds_out,
                        from_trait_type,
                        is_async_out,
                    );
                }
                let mut traits = self.extract_trait_bounds(&imp.bounds);
                if traits.is_empty() {
                    return None;
                }
                *from_trait_type = true;
                let first = traits.remove(0);
                for extra in traits {
                    if bounds_out.len() < MAX_TRAIT_BOUNDS && !bounds_out.contains(&extra) {
                        bounds_out.push(extra);
                    }
                }
                Some(first)
            }
            Type::Path(path) if path.qself.is_none() => {
                if wrappers.len() < MAX_WRAPPERS
                    && let Some(last) = path.path.segments.last()
                    && let syn::PathArguments::AngleBracketed(args) = &last.arguments
                {
                    if !*is_async_out
                        && wrappers
                            .iter()
                            .all(|w| matches!(w, Wrapper::Pin | Wrapper::Box))
                        && (last.ident == "BoxFuture" || last.ident == "LocalBoxFuture")
                        && let Some(out_ty) = args.args.iter().find_map(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Some(inner),
                            _ => None,
                        })
                    {
                        wrappers.clear();
                        *is_async_out = true;
                        return self.extract_type_inner(
                            out_ty,
                            generic_mode,
                            wrappers,
                            key_out,
                            allow_key,
                            err_out,
                            allow_err,
                            bounds_out,
                            from_trait_type,
                            is_async_out,
                        );
                    }
                    if !*is_async_out
                        && wrappers.is_empty()
                        && self.is_tokio_join_handle_path(&path.path)
                        && let Some(out_ty) = args.args.iter().find_map(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Some(inner),
                            _ => None,
                        })
                    {
                        *is_async_out = true;
                        wrappers.push(Wrapper::Fallible);
                        return self.extract_type_inner(
                            out_ty,
                            generic_mode,
                            wrappers,
                            key_out,
                            allow_key,
                            err_out,
                            false,
                            bounds_out,
                            from_trait_type,
                            is_async_out,
                        );
                    }
                    if is_map_type_ident(&last.ident) {
                        let mut type_args = args.args.iter().filter_map(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Some(inner),
                            _ => None,
                        });
                        if let (Some(k_ty), Some(v_ty)) = (type_args.next(), type_args.next()) {
                            wrappers.push(Wrapper::Map);
                            if allow_key
                                && key_out.is_none()
                                && let Some((k_ref, _)) = self.extract_type_ref_inner(
                                    k_ty,
                                    generic_mode,
                                    false,
                                    false,
                                    false,
                                )
                            {
                                *key_out = Some(Box::new(k_ref));
                            }
                            if let Some(val_path) = self.extract_type_inner(
                                v_ty,
                                generic_mode,
                                wrappers,
                                key_out,
                                false,
                                err_out,
                                false,
                                bounds_out,
                                from_trait_type,
                                is_async_out,
                            ) {
                                return Some(val_path);
                            }
                            if key_out.is_some() {
                                return Some(Vec::new());
                            }
                            return None;
                        }
                    } else if last.ident == "Result" {
                        let mut type_args = args.args.iter().filter_map(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Some(inner),
                            _ => None,
                        });
                        if let Some(ok_ty) = type_args.next() {
                            wrappers.push(Wrapper::Fallible);
                            if let Some(err_ty) = type_args.next()
                                && allow_err
                                && err_out.is_none()
                                && let Some((e_ref, _)) = self.extract_type_ref_inner(
                                    err_ty,
                                    generic_mode,
                                    false,
                                    false,
                                    false,
                                )
                            {
                                *err_out = Some(Box::new(e_ref));
                            }
                            if let Some(ok_path) = self.extract_type_inner(
                                ok_ty,
                                generic_mode,
                                wrappers,
                                key_out,
                                allow_key,
                                err_out,
                                false,
                                bounds_out,
                                from_trait_type,
                                is_async_out,
                            ) {
                                return Some(ok_path);
                            }
                            if err_out.is_some() {
                                return Some(Vec::new());
                            }
                            return None;
                        }
                    } else if let Some(wrapper) = classify_wrapper(&path.path)
                        && let Some(inner) = args.args.iter().find_map(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Some(inner),
                            _ => None,
                        })
                    {
                        wrappers.push(wrapper);
                        return self.extract_type_inner(
                            inner,
                            generic_mode,
                            wrappers,
                            key_out,
                            allow_key,
                            err_out,
                            allow_err && wrapper.is_auto_deref(),
                            bounds_out,
                            from_trait_type,
                            is_async_out,
                        );
                    }
                }
                let expanded = self.expand_self_path(&path.path)?;
                if expanded.len() == 1 && self.is_generic(&expanded[0]) {
                    return match generic_mode {
                        GenericMode::Filter => None,
                        GenericMode::FieldBounds => {
                            let mut traits = self.bounds_for_generic(&expanded[0]);
                            if traits.is_empty() {
                                return None;
                            }
                            *from_trait_type = true;
                            let first = traits.remove(0);
                            for extra in traits {
                                if bounds_out.len() < MAX_TRAIT_BOUNDS
                                    && !bounds_out.contains(&extra)
                                {
                                    bounds_out.push(extra);
                                }
                            }
                            Some(first)
                        }
                        GenericMode::KeepWithBounds => {
                            for bound in self.bounds_for_generic(&expanded[0]) {
                                if bounds_out.len() < MAX_TRAIT_BOUNDS
                                    && !bounds_out.contains(&bound)
                                {
                                    bounds_out.push(bound);
                                }
                            }
                            Some(expanded)
                        }
                    };
                }
                Some(expanded)
            }
            _ => None,
        }
    }

    fn local_type_from_syn(&self, ty: &Type) -> Option<LocalType> {
        self.local_type_from_syn_depth(ty, 0)
    }

    fn local_type_from_syn_depth(&self, ty: &Type, depth: u8) -> Option<LocalType> {
        match ty {
            Type::Reference(r) => self.local_type_from_syn_depth(&r.elem, depth),
            Type::Paren(p) => self.local_type_from_syn_depth(&p.elem, depth),
            Type::Group(g) => self.local_type_from_syn_depth(&g.elem, depth),
            Type::Tuple(tuple)
                if !tuple.elems.is_empty()
                    && tuple.elems.len() <= MAX_TUPLE_ARITY
                    && depth < MAX_TUPLE_DEPTH =>
            {
                let elems: Vec<Option<LocalType>> = tuple
                    .elems
                    .iter()
                    .map(|elem| self.local_type_from_syn_depth(elem, depth + 1))
                    .collect();
                elems
                    .iter()
                    .any(Option::is_some)
                    .then_some(LocalType::Tuple(elems))
            }
            _ => {
                let (extracted, from_trait_type) =
                    self.extract_type_ref_with_flag(ty, GenericMode::KeepWithBounds, false)?;
                if from_trait_type {
                    Some(LocalType::Chain {
                        root: ReceiverRoot::Type(extracted),
                        steps: Vec::new(),
                    })
                } else {
                    LocalType::from_type_ref(extracted)
                }
            }
        }
    }

    fn pre_scan_items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Mod(module) => {
                    if let Some((_, inner_items)) = &module.content {
                        self.module.push(identifier(&module.ident));
                        self.pre_scan_items(inner_items);
                        self.module.pop();
                    }
                }
                Item::Struct(value) => {
                    let name = identifier(&value.ident);
                    let prev_floor = self.push_generics_floor();
                    let prev_owner = self.owner.replace(vec![name.clone()]);
                    let info = self.with_generics_ret(&value.generics, |this| {
                        this.extract_local_struct_info(&value.fields)
                    });
                    self.owner = prev_owner;
                    self.pop_generics_floor(prev_floor);
                    insert_unique(&mut self.local_structs, (self.module.clone(), name), info);
                }
                Item::Enum(value) => {
                    let name = identifier(&value.ident);
                    let prev_floor = self.push_generics_floor();
                    let prev_owner = self.owner.replace(vec![name.clone()]);
                    let info = self.with_generics_ret(&value.generics, |this| {
                        this.extract_local_enum_info(&value.variants)
                    });
                    self.owner = prev_owner;
                    self.pop_generics_floor(prev_floor);
                    insert_unique(&mut self.local_enums, (self.module.clone(), name), info);
                }
                Item::Type(value) => {
                    let name = identifier(&value.ident);
                    let prev_floor = self.push_generics_floor();
                    let ty = self.with_generics_ret(&value.generics, |this| {
                        this.extract_type_ref(&value.ty, GenericMode::Filter, false)
                    });
                    self.pop_generics_floor(prev_floor);
                    if let Some(ty) = ty {
                        insert_unique(&mut self.local_aliases, (self.module.clone(), name), ty);
                    }
                }
                Item::Fn(function) => {
                    let name = identifier(&function.sig.ident);
                    if is_fixture_attr(&function.attrs) {
                        self.local_fixtures
                            .insert((self.module.clone(), name.clone()));
                    }
                    if let syn::ReturnType::Type(_, ret_ty) = &function.sig.output {
                        let is_async = function.sig.asyncness.is_some();
                        let prev_floor = self.push_generics_floor();
                        let ty = self.with_generics_ret(&function.sig.generics, |this| {
                            this.extract_type_ref(ret_ty, GenericMode::Filter, is_async)
                        });
                        self.pop_generics_floor(prev_floor);
                        if let Some(ty) = ty {
                            insert_unique(
                                &mut self.local_returns,
                                (self.module.clone(), None, name),
                                ty,
                            );
                        }
                    }
                }
                Item::Use(value) => {
                    let mut prefix = Vec::with_capacity(4);
                    self.pre_scan_use_tree(&value.tree, &mut prefix);
                }
                Item::Const(value) => {
                    if let Some(sql) = expr_static_str(&value.expr) {
                        insert_unique(
                            &mut self.local_const_strs,
                            (self.module.clone(), identifier(&value.ident)),
                            sql,
                        );
                    }
                }
                Item::Impl(implementation) => {
                    let owner = type_path(&implementation.self_ty);
                    let owner_name = owner.as_ref().and_then(|p| p.last()).cloned();
                    let prev_floor = self.push_generics_floor();
                    let prev_owner = std::mem::replace(&mut self.owner, owner);
                    self.with_generics(&implementation.generics, |this| {
                        this.pre_scan_impl_items(&implementation.items, owner_name.as_deref());
                    });
                    self.owner = prev_owner;
                    self.pop_generics_floor(prev_floor);
                }
                Item::Macro(mac) if mac.ident.is_none() => {
                    let name = mac
                        .mac
                        .path
                        .segments
                        .last()
                        .map(|seg| identifier(&seg.ident));
                    match name.as_deref() {
                        Some("cfg_if") => {
                            if let Ok(branches) = mac.mac.parse_body_with(parse_cfg_if_items) {
                                for branch in branches {
                                    self.pre_scan_items(&branch);
                                }
                            }
                        }
                        Some("thread_local") => {
                            if let Ok(entries) = mac.mac.parse_body_with(parse_thread_local_entries)
                            {
                                for entry in entries {
                                    let sym_name = identifier(&entry.ident);
                                    if let Some(ty) =
                                        self.extract_type_ref(&entry.ty, GenericMode::Filter, false)
                                    {
                                        insert_unique(
                                            &mut self.local_thread_locals,
                                            (self.module.clone(), sym_name),
                                            ty,
                                        );
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn pre_scan_use_tree(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(part) => {
                let saved = prefix.len();
                prefix.push(identifier(&part.ident));
                self.pre_scan_use_tree(&part.tree, prefix);
                prefix.truncate(saved);
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.pre_scan_use_tree(item, prefix);
                }
            }
            UseTree::Glob(_) => {
                self.local_use_globs
                    .entry(self.module.clone())
                    .or_default()
                    .push(prefix.clone());
            }
            UseTree::Name(name) => {
                let n = identifier(&name.ident);
                if n == "self" {
                    if let Some(alias) = prefix.last().cloned() {
                        self.local_use_aliases
                            .entry((self.module.clone(), alias))
                            .or_default()
                            .push(prefix.clone());
                    }
                } else {
                    let mut full = Vec::with_capacity(prefix.len() + 1);
                    full.extend(prefix.iter().cloned());
                    full.push(n.clone());
                    self.local_use_aliases
                        .entry((self.module.clone(), n))
                        .or_default()
                        .push(full);
                }
            }
            UseTree::Rename(rename) => {
                let alias = identifier(&rename.rename);
                let full = if rename.ident == "self" {
                    prefix.clone()
                } else {
                    let mut p = Vec::with_capacity(prefix.len() + 1);
                    p.extend(prefix.iter().cloned());
                    p.push(identifier(&rename.ident));
                    p
                };
                self.local_use_aliases
                    .entry((self.module.clone(), alias))
                    .or_default()
                    .push(full);
            }
        }
    }

    fn resolve_local_module_candidates(&self, mod_path: &[String]) -> Vec<Vec<String>> {
        if mod_path.is_empty() {
            return vec![self.module.clone()];
        }
        match mod_path[0].as_str() {
            "crate" => vec![mod_path[1..].to_vec()],
            "self" => {
                let mut resolved = self.module.clone();
                resolved.extend(mod_path[1..].iter().cloned());
                vec![resolved]
            }
            "super" => {
                let supers = mod_path
                    .iter()
                    .take_while(|s| s.as_str() == "super")
                    .count();
                if supers > self.module.len() {
                    return Vec::new();
                }
                let mut resolved = self.module[..self.module.len() - supers].to_vec();
                resolved.extend(mod_path[supers..].iter().cloned());
                vec![resolved]
            }
            _ => {
                let mut rel = self.module.clone();
                rel.extend(mod_path.iter().cloned());
                let mut out = vec![rel];
                if !self.module.is_empty() {
                    out.push(mod_path.to_vec());
                }
                out
            }
        }
    }

    fn fixture_in_scope(&self, name: &str) -> bool {
        if self
            .local_fixtures
            .contains(&(self.module.clone(), name.to_owned()))
        {
            return true;
        }
        if let Some(paths) = self
            .local_use_aliases
            .get(&(self.module.clone(), name.to_owned()))
        {
            for path in paths {
                if let Some((item_name, mod_part)) = path.split_last() {
                    for target_mod in self.resolve_local_module_candidates(mod_part) {
                        if self
                            .local_fixtures
                            .contains(&(target_mod, item_name.clone()))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        if let Some(globs) = self.local_use_globs.get(&self.module) {
            for glob_mod in globs {
                for target_mod in self.resolve_local_module_candidates(glob_mod) {
                    if self.local_fixtures.contains(&(target_mod, name.to_owned())) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn record_rstest_fixture_calls(&mut self, function: &syn::ItemFn) {
        if !is_rstest_attr(&function.attrs) && !is_fixture_attr(&function.attrs) {
            return;
        }
        let fn_name = identifier(&function.sig.ident);
        for input in &function.sig.inputs {
            let syn::FnArg::Typed(param) = input else {
                continue;
            };
            let mut explicit_from: Option<(Vec<String>, Span)> = None;
            let mut non_fixture_param = false;
            for attr in &param.attrs {
                let Some(last) = attr.path().segments.last() else {
                    continue;
                };
                if last.ident == "from"
                    && let syn::Meta::List(list) = &attr.meta
                    && let Ok(path) = list.parse_args::<syn::Path>()
                {
                    explicit_from = Some((path_parts(&path), path.span()));
                } else if last.ident == "with"
                    && let syn::Meta::List(list) = &attr.meta
                    && let Ok(args) =
                        list.parse_args_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                {
                    for arg in &args {
                        self.visit_expr(arg);
                    }
                } else if matches!(
                    last.ident.to_string().as_str(),
                    "case" | "values" | "files" | "default"
                ) {
                    non_fixture_param = true;
                }
            }
            if let Some((path, span)) = explicit_from {
                self.reference(path, Kind::Call, span, false);
            } else if !non_fixture_param && let Some(ident) = param_binding_ident(&param.pat) {
                let name = identifier(ident);
                if name != fn_name && self.fixture_in_scope(&name) {
                    self.reference(vec![name], Kind::Call, ident.span(), false);
                }
            }
        }
    }

    fn visit_macro_tokens_fallback(&mut self, tokens: proc_macro2::TokenStream, depth: u8) {
        use proc_macro2::{Delimiter, Spacing, TokenTree};
        use syn::parse::Parser as _;
        if depth >= 16 {
            return;
        }
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0usize;
        while i < trees.len() {
            match &trees[i] {
                TokenTree::Group(group) => {
                    if group.delimiter() == Delimiter::Brace
                        && let Ok(block) = syn::parse2::<syn::Block>(
                            proc_macro2::TokenStream::from(trees[i].clone()),
                        )
                    {
                        self.visit_block(&block);
                    } else if matches!(
                        group.delimiter(),
                        Delimiter::Parenthesis | Delimiter::Bracket
                    ) && let Ok(exprs) =
                        Punctuated::<Expr, Token![,]>::parse_terminated.parse2(group.stream())
                    {
                        for expr in &exprs {
                            self.visit_expr(expr);
                        }
                    } else {
                        self.visit_macro_tokens_fallback(group.stream(), depth + 1);
                    }
                    i += 1;
                }
                TokenTree::Ident(first_ident) => {
                    let after_dot =
                        i > 0 && matches!(&trees[i - 1], TokenTree::Punct(p) if p.as_char() == '.');
                    let mut path = vec![identifier(first_ident)];
                    let span = first_ident.span();
                    let mut end = i + 1;
                    if !after_dot {
                        while end + 2 < trees.len()
                            && matches!(
                                &trees[end],
                                TokenTree::Punct(p) if p.as_char() == ':' && p.spacing() == Spacing::Joint
                            )
                            && matches!(&trees[end + 1], TokenTree::Punct(p) if p.as_char() == ':')
                            && let TokenTree::Ident(seg) = &trees[end + 2]
                        {
                            path.push(identifier(seg));
                            end += 3;
                        }
                    }
                    if end + 1 < trees.len()
                        && matches!(&trees[end], TokenTree::Punct(p) if p.as_char() == '!')
                        && let TokenTree::Group(group) = &trees[end + 1]
                    {
                        let is_proptest = path.last().map(String::as_str) == Some("proptest");
                        if !is_proptest {
                            let mut mac_stream = proc_macro2::TokenStream::new();
                            for tt in &trees[i..=end + 1] {
                                mac_stream.extend(std::iter::once(tt.clone()));
                            }
                            if let Ok(inner_mac) = syn::parse2::<syn::Macro>(mac_stream) {
                                let before = self.syntax.references.len();
                                self.visit_macro(&inner_mac);
                                if self.syntax.references.len() == before {
                                    self.visit_macro_tokens_fallback(group.stream(), depth + 1);
                                }
                                i = end + 2;
                                continue;
                            }
                        }
                        self.visit_macro_tokens_fallback(group.stream(), depth + 1);
                        i = end + 2;
                        continue;
                    }
                    if end < trees.len()
                        && let TokenTree::Group(group) = &trees[end]
                        && group.delimiter() == Delimiter::Parenthesis
                    {
                        if after_dot {
                            self.reference(path, Kind::Method, span, true);
                        } else if path.len() > 1 || !is_rust_keyword(&path[0]) {
                            self.reference(path, Kind::Call, span, false);
                        }
                        if let Ok(exprs) =
                            Punctuated::<Expr, Token![,]>::parse_terminated.parse2(group.stream())
                        {
                            for expr in &exprs {
                                self.visit_expr(expr);
                            }
                        } else {
                            self.visit_macro_tokens_fallback(group.stream(), depth + 1);
                        }
                        i = end + 1;
                        continue;
                    }
                    if !after_dot && (path.len() > 1 || !is_rust_keyword(&path[0])) {
                        self.reference(path, Kind::Reference, span, false);
                    }
                    i = end;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    fn pre_scan_impl_items(&mut self, items: &[syn::ImplItem], owner_name: Option<&str>) {
        for impl_item in items {
            match impl_item {
                syn::ImplItem::Fn(method) => {
                    if let syn::ReturnType::Type(_, ret_ty) = &method.sig.output {
                        let name = identifier(&method.sig.ident);
                        let is_async = method.sig.asyncness.is_some();
                        let ty = self.with_generics_ret(&method.sig.generics, |this| {
                            this.extract_type_ref(ret_ty, GenericMode::Filter, is_async)
                        });
                        if let (Some(owner_name), Some(ty)) = (owner_name, ty) {
                            insert_unique(
                                &mut self.local_returns,
                                (self.module.clone(), Some(owner_name.to_owned()), name),
                                ty,
                            );
                        }
                    }
                }
                syn::ImplItem::Macro(mac)
                    if mac
                        .mac
                        .path
                        .segments
                        .last()
                        .is_some_and(|s| s.ident == "cfg_if") =>
                {
                    if let Ok(branches) = mac.mac.parse_body_with(parse_cfg_if_impl_items) {
                        for branch in branches {
                            self.pre_scan_impl_items(&branch, owner_name);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn extract_local_struct_info(&self, fields: &syn::Fields) -> LocalStructInfo {
        let mut named = HashMap::new();
        let mut unnamed = Vec::new();
        match fields {
            syn::Fields::Named(f) => {
                for field in &f.named {
                    if let Some(ident) = &field.ident
                        && let Some(ty) =
                            self.extract_type_ref(&field.ty, GenericMode::Filter, false)
                    {
                        named.insert(identifier(ident), ty);
                    }
                }
            }
            syn::Fields::Unnamed(f) => {
                unnamed.reserve(f.unnamed.len());
                for field in &f.unnamed {
                    unnamed.push(self.extract_type_ref(&field.ty, GenericMode::Filter, false));
                }
            }
            syn::Fields::Unit => {}
        }
        LocalStructInfo { named, unnamed }
    }

    fn extract_local_enum_info(
        &self,
        variants: &Punctuated<syn::Variant, Token![,]>,
    ) -> LocalEnumInfo {
        let mut map = HashMap::with_capacity(variants.len());
        for variant in variants {
            let vname = identifier(&variant.ident);
            let fields = match &variant.fields {
                syn::Fields::Unit => LocalVariantFields::Unit,
                syn::Fields::Unnamed(u) => LocalVariantFields::Tuple(
                    u.unnamed
                        .iter()
                        .map(|f| self.extract_type_ref(&f.ty, GenericMode::Filter, false))
                        .collect(),
                ),
                syn::Fields::Named(n) => {
                    let mut fmap = HashMap::with_capacity(n.named.len());
                    for field in &n.named {
                        if let Some(ident) = &field.ident
                            && let Some(ty) =
                                self.extract_type_ref(&field.ty, GenericMode::Filter, false)
                        {
                            fmap.insert(identifier(ident), ty);
                        }
                    }
                    LocalVariantFields::Struct(fmap)
                }
            };
            map.insert(vname, fields);
        }
        LocalEnumInfo { variants: map }
    }

    fn resolve_module_and_name_from(
        base_mod: &[String],
        path: &[String],
    ) -> Option<(Vec<String>, String)> {
        let (last, prefix) = path.split_last()?;
        if matches!(last.as_str(), "self" | "super" | "crate") {
            return None;
        }
        let mut cur_mod = base_mod.to_vec();
        for (idx, seg) in prefix.iter().enumerate() {
            match seg.as_str() {
                "self" => {
                    if idx != 0 {
                        return None;
                    }
                }
                "super" => {
                    cur_mod.pop()?;
                }
                "crate" => return None,
                _ => cur_mod.push(seg.clone()),
            }
        }
        Some((cur_mod, last.clone()))
    }

    fn peel_local_alias_key(&self, mut key: (Vec<String>, String)) -> (Vec<String>, String) {
        for _ in 0..MAX_LOCAL_ALIAS_HOPS {
            let Some(Some(alias_ty)) = self.local_aliases.get(&key) else {
                break;
            };
            if !alias_ty.wrappers.is_empty()
                || alias_ty.key.is_some()
                || alias_ty.err.is_some()
                || alias_ty.is_async
            {
                break;
            }
            let Some(next) = Self::resolve_module_and_name_from(&key.0, &alias_ty.path) else {
                break;
            };
            key = next;
        }
        key
    }

    fn peel_local_type_aliases(&self, mut ty: TypeRef) -> TypeRef {
        for _ in 0..MAX_LOCAL_ALIAS_HOPS {
            let Some(key) = Self::resolve_module_and_name_from(&self.module, &ty.path) else {
                break;
            };
            if key.0 != self.module {
                break;
            }
            let Some(Some(alias_ty)) = self.local_aliases.get(&key) else {
                break;
            };
            let mut combined = ty.wrappers;
            for &w in &alias_ty.wrappers {
                if combined.len() < MAX_WRAPPERS {
                    combined.push(w);
                }
            }
            ty = TypeRef {
                path: alias_ty.path.clone(),
                wrappers: combined,
                key: ty.key.or_else(|| alias_ty.key.clone()),
                err: ty.err.or_else(|| alias_ty.err.clone()),
                bounds: if ty.bounds.is_empty() {
                    alias_ty.bounds.clone()
                } else {
                    ty.bounds
                },
                is_async: ty.is_async || alias_ty.is_async,
            };
        }
        ty
    }

    fn lookup_local_struct(&self, path: &[String]) -> Option<ResolvedStruct<'_>> {
        if path.len() == 1
            && let Some((_, info)) = self.block_structs.iter().rev().find(|(n, _)| n == &path[0])
        {
            return Some(ResolvedStruct::SameModule(info));
        }
        let key = Self::resolve_module_and_name_from(&self.module, path)?;
        let resolved = self.peel_local_alias_key(key);
        let info = self.local_structs.get(&resolved)?.as_ref()?;
        if resolved.0 == self.module {
            Some(ResolvedStruct::SameModule(info))
        } else {
            Some(ResolvedStruct::OtherModule(relative_module_path(
                &self.module,
                &resolved.0,
                &resolved.1,
            )))
        }
    }

    fn lookup_local_enum_variant(
        &self,
        enum_path: &[String],
        variant: &str,
    ) -> Option<ResolvedVariant<'_>> {
        if enum_path.len() == 1
            && let Some((_, info)) = self
                .block_enums
                .iter()
                .rev()
                .find(|(n, _)| n == &enum_path[0])
        {
            return info.variants.get(variant).map(ResolvedVariant::SameModule);
        }
        let key = Self::resolve_module_and_name_from(&self.module, enum_path)?;
        let resolved = self.peel_local_alias_key(key);
        let info = self.local_enums.get(&resolved)?.as_ref()?;
        let fields = info.variants.get(variant)?;
        if resolved.0 == self.module {
            Some(ResolvedVariant::SameModule(fields))
        } else {
            let mut full = relative_module_path(&self.module, &resolved.0, &resolved.1);
            full.push(variant.to_owned());
            Some(ResolvedVariant::OtherModule(full))
        }
    }

    fn lookup_unqualified_enum_variant(
        &self,
        variant: &str,
        scrutinee: Option<&LocalType>,
    ) -> Option<ResolvedVariant<'_>> {
        // 1. Disambiguate using the scrutinee's resolved type when known.
        if let Some(scrutinee) = scrutinee
            && let Some(tr) = self.resolve_local_type_in_file(scrutinee)
        {
            let tr = self.peel_local_type_aliases(tr);
            if tr.wrappers.is_empty() && !tr.is_async && !tr.path.is_empty() {
                if let Some(found) = self.lookup_local_enum_variant(&tr.path, variant) {
                    return Some(found);
                }
                // If the scrutinee is a known concrete type (either a same-file enum
                // lacking this variant, a same-file struct, or an imported external
                // enum), never guess a different same-file enum.
                return None;
            }
        }
        // 2. Scrutinee type is unknown in-file: allow ONLY when exactly one enum
        // in the entire file defines this variant.
        let mut unique_same_mod: Option<&LocalVariantFields> = None;
        let mut unique_other_mod: Option<(&[String], &str)> = None;
        let mut matches_found = 0usize;

        for (_, info) in &self.block_enums {
            if let Some(fields) = info.variants.get(variant) {
                matches_found += 1;
                if matches_found > 1 {
                    return Some(ResolvedVariant::Ambiguous);
                }
                unique_same_mod = Some(fields);
            }
        }
        for ((def_mod, def_name), maybe_info) in &self.local_enums {
            let Some(info) = maybe_info else {
                continue;
            };
            if let Some(fields) = info.variants.get(variant) {
                matches_found += 1;
                if matches_found > 1 {
                    return Some(ResolvedVariant::Ambiguous);
                }
                if def_mod == &self.module {
                    unique_same_mod = Some(fields);
                } else {
                    unique_other_mod = Some((def_mod.as_slice(), def_name.as_str()));
                }
            }
        }
        if matches_found == 1 {
            if let Some(fields) = unique_same_mod {
                return Some(ResolvedVariant::SameModule(fields));
            }
            if let Some((def_mod, def_name)) = unique_other_mod {
                let mut full = relative_module_path(&self.module, def_mod, def_name);
                full.push(variant.to_owned());
                return Some(ResolvedVariant::OtherModule(full));
            }
        }
        None
    }

    fn resolve_local_type_in_file(&self, ty: &LocalType) -> Option<TypeRef> {
        let mut cur = match ty {
            LocalType::Tuple(_) | LocalType::FallibleTuple(_) | LocalType::Async { .. } => {
                return None;
            }
            LocalType::Direct(path) => {
                if path.len() == 1 && self.is_generic(&path[0]) {
                    return None;
                }
                return Some(self.peel_local_type_aliases(TypeRef {
                    path: path.clone(),
                    wrappers: Vec::new(),
                    key: None,
                    err: None,
                    bounds: Vec::new(),
                    is_async: false,
                }));
            }
            LocalType::Chain { root, steps } => {
                let base = self.eval_local_root(root)?;
                let mut acc = base;
                for step in steps {
                    acc = self.apply_local_step(acc, step)?;
                }
                acc
            }
        };
        if cur.path.len() == 1 && self.is_generic(&cur.path[0]) {
            return None;
        }
        cur = self.peel_local_type_aliases(cur);
        Some(cur)
    }

    fn eval_local_root(&self, root: &ReceiverRoot) -> Option<TypeRef> {
        match root {
            ReceiverRoot::Type(ty) => {
                if ty.path.len() == 1 && self.is_generic(&ty.path[0]) {
                    return None;
                }
                Some(ty.clone())
            }
            ReceiverRoot::Call(path) | ReceiverRoot::CallWithArg { path, .. } => {
                if let Some((def_mod, fn_name)) =
                    Self::resolve_module_and_name_from(&self.module, path)
                    && def_mod == self.module
                    && let Some(Some(ret)) = self.local_returns.get(&(def_mod, None, fn_name))
                {
                    return Some(ret.clone());
                }
                if path.len() >= 2 {
                    let (method, owner_path) = path.split_last()?;
                    let (def_mod, owner_name) =
                        Self::resolve_module_and_name_from(&self.module, owner_path)?;
                    let (def_mod, owner_name) = self.peel_local_alias_key((def_mod, owner_name));
                    if def_mod == self.module
                        && let Some(Some(ret)) =
                            self.local_returns
                                .get(&(def_mod, Some(owner_name), method.clone()))
                    {
                        return Some(ret.clone());
                    }
                }
                None
            }
            ReceiverRoot::Value(path) => {
                if path.len() >= 2
                    && path
                        .last()
                        .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_uppercase()))
                {
                    let (variant, enum_path) = path.split_last()?;
                    if self.lookup_local_enum_variant(enum_path, variant).is_some() {
                        return Some(TypeRef {
                            path: enum_path.to_vec(),
                            wrappers: Vec::new(),
                            key: None,
                            err: None,
                            bounds: Vec::new(),
                            is_async: false,
                        });
                    }
                }
                if self.lookup_local_struct(path).is_some() {
                    return Some(TypeRef {
                        path: path.clone(),
                        wrappers: Vec::new(),
                        key: None,
                        err: None,
                        bounds: Vec::new(),
                        is_async: false,
                    });
                }
                None
            }
        }
    }

    fn apply_local_step(&self, mut cur: TypeRef, step: &ReceiverStep) -> Option<TypeRef> {
        cur = self.peel_local_type_aliases(cur);
        match step {
            ReceiverStep::Await => {
                if cur.is_async {
                    cur.is_async = false;
                    Some(cur)
                } else {
                    None
                }
            }
            ReceiverStep::Wrap(w) => {
                if cur.is_async || cur.wrappers.len() >= MAX_WRAPPERS {
                    return None;
                }
                cur.wrappers.insert(0, *w);
                Some(cur)
            }
            ReceiverStep::Deref => {
                if cur.is_async {
                    return None;
                }
                if cur.wrappers.first().is_some_and(|w| w.is_auto_deref()) {
                    cur.wrappers.remove(0);
                    Some(cur)
                } else if cur.wrappers.is_empty() {
                    Some(cur)
                } else {
                    None
                }
            }
            ReceiverStep::Unwrap => {
                if cur.is_async {
                    return None;
                }
                while cur.wrappers.first().is_some_and(|w| w.is_auto_deref()) {
                    cur.wrappers.remove(0);
                    cur = self.peel_local_type_aliases(cur);
                }
                if cur.wrappers.first() == Some(&Wrapper::Fallible) {
                    cur.wrappers.remove(0);
                    cur.err = None;
                    (!cur.path.is_empty() || cur.key.is_some()).then_some(cur)
                } else {
                    None
                }
            }
            ReceiverStep::UnwrapErr => {
                if cur.is_async {
                    return None;
                }
                while cur.wrappers.first().is_some_and(|w| w.is_auto_deref()) {
                    cur.wrappers.remove(0);
                    cur = self.peel_local_type_aliases(cur);
                }
                if cur.wrappers.first() == Some(&Wrapper::Fallible) {
                    cur.err.map(|e| *e)
                } else {
                    None
                }
            }
            ReceiverStep::Index | ReceiverStep::IterElem | ReceiverStep::ClosureItem => {
                if cur.is_async {
                    return None;
                }
                while cur.wrappers.first().is_some_and(|w| w.is_auto_deref()) {
                    cur.wrappers.remove(0);
                    cur = self.peel_local_type_aliases(cur);
                }
                match cur.wrappers.first().copied() {
                    Some(
                        Wrapper::Collection | Wrapper::Iter | Wrapper::Set | Wrapper::Fallible,
                    ) => {
                        let top = cur.wrappers.remove(0);
                        if top == Wrapper::Fallible {
                            cur.err = None;
                        }
                        (!cur.path.is_empty() || cur.key.is_some()).then_some(cur)
                    }
                    _ => None,
                }
            }
            ReceiverStep::TupleField(_) => None,
            ReceiverStep::Field(name) => {
                if cur.is_async {
                    return None;
                }
                while cur.wrappers.first().is_some_and(|w| w.is_auto_deref()) {
                    cur.wrappers.remove(0);
                    cur = self.peel_local_type_aliases(cur);
                }
                if !cur.wrappers.is_empty() {
                    return None;
                }
                if let Some((variant, member)) = name.split_once("::") {
                    if let Some(ResolvedVariant::SameModule(fields)) =
                        self.lookup_local_enum_variant(&cur.path, variant)
                    {
                        return fields.field(member).cloned();
                    }
                    return None;
                }
                match self.lookup_local_struct(&cur.path)? {
                    ResolvedStruct::SameModule(info) => info.field(name).cloned(),
                    ResolvedStruct::OtherModule(_) => None,
                }
            }
            ReceiverStep::Method(method) => {
                if cur.is_async {
                    return None;
                }
                match cur.wrappers.first().copied() {
                    Some(Wrapper::Fallible) => match method.as_str() {
                        "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
                        | "unwrap_or_default" | "unwrap_unchecked" => {
                            cur.wrappers.remove(0);
                            cur.err = None;
                            (!cur.path.is_empty() || cur.key.is_some()).then_some(cur)
                        }
                        "unwrap_err" | "expect_err" => cur.err.map(|e| *e),
                        "err" => {
                            let mut err = *cur.err?;
                            if err.wrappers.len() >= MAX_WRAPPERS {
                                return None;
                            }
                            err.wrappers.insert(0, Wrapper::Fallible);
                            Some(err)
                        }
                        "ok" | "context" | "with_context" | "map_err" => {
                            cur.err = None;
                            (!cur.path.is_empty() || cur.key.is_some()).then_some(cur)
                        }
                        "as_deref" | "as_deref_mut" => {
                            if cur.wrappers.get(1).is_some_and(|w| w.is_auto_deref()) {
                                cur.wrappers.remove(1);
                            }
                            Some(cur)
                        }
                        "as_ref" | "as_mut" | "cloned" | "copied" | "inspect" | "inspect_err"
                        | "or" | "or_else" | "filter" | "take" | "replace" | "clone" => Some(cur),
                        _ => None,
                    },
                    Some(Wrapper::Collection) => match method.as_str() {
                        "as_slice" | "as_mut_slice" | "to_vec" | "clone" => Some(cur),
                        "iter" | "iter_mut" | "into_iter" => {
                            cur.wrappers[0] = Wrapper::Iter;
                            Some(cur)
                        }
                        "get" | "get_mut" | "first" | "first_mut" | "last" | "last_mut" | "pop" => {
                            cur.wrappers[0] = Wrapper::Fallible;
                            Some(cur)
                        }
                        _ => None,
                    },
                    Some(Wrapper::Iter) => match method.as_str() {
                        "next" | "next_back" | "last" | "nth" | "find" => {
                            cur.wrappers[0] = Wrapper::Fallible;
                            Some(cur)
                        }
                        _ => None,
                    },
                    Some(w) if w.is_auto_deref() => match method.as_str() {
                        "clone" => Some(cur),
                        "deref" | "deref_mut" | "as_ref" | "as_mut" => {
                            cur.wrappers.remove(0);
                            Some(cur)
                        }
                        _ => {
                            cur.wrappers.remove(0);
                            self.apply_local_step(cur, step)
                        }
                    },
                    None => {
                        let (def_mod, owner_name) =
                            Self::resolve_module_and_name_from(&self.module, &cur.path)?;
                        let (def_mod, owner_name) =
                            self.peel_local_alias_key((def_mod, owner_name));
                        if def_mod != self.module {
                            return None;
                        }
                        self.local_returns
                            .get(&(def_mod, Some(owner_name), method.clone()))
                            .and_then(|opt| opt.clone())
                    }
                    _ => None,
                }
            }
        }
    }

    fn extract_turbofish_wrapper_ctor(&self, path: &syn::Path) -> Option<LocalType> {
        let len = path.segments.len();
        if len < 2 {
            return None;
        }
        let method = path.segments[len - 1].ident.to_string();
        if !matches!(
            method.as_str(),
            "new" | "with_capacity" | "default" | "from"
        ) {
            return None;
        }
        let owner_seg = &path.segments[len - 2];
        if !matches!(owner_seg.arguments, syn::PathArguments::AngleBracketed(_)) {
            return None;
        }
        let mut type_path = path.clone();
        type_path.segments.pop();
        type_path.segments.pop_punct();
        if !is_map_type_ident(&owner_seg.ident) && classify_wrapper(&type_path).is_none() {
            return None;
        }
        let ty = Type::Path(syn::TypePath {
            qself: None,
            path: type_path,
        });
        self.local_type_from_syn(&ty)
    }

    fn extract_conversion_qself_type(
        &self,
        qself: &syn::QSelf,
        path: &syn::Path,
        method_name: &str,
    ) -> Option<LocalType> {
        let len = path.segments.len();
        if len < 2 {
            return None;
        }
        let trait_seg = &path.segments[len - 2];
        match method_name {
            "from" if trait_seg.ident == "From" => self.local_type_from_syn(&qself.ty),
            "try_from" if trait_seg.ident == "TryFrom" => self
                .local_type_from_syn(&qself.ty)?
                .wrap_with(Wrapper::Fallible),
            "from_str" if trait_seg.ident == "FromStr" => self
                .local_type_from_syn(&qself.ty)?
                .wrap_with(Wrapper::Fallible),
            "into" if trait_seg.ident == "Into" => {
                let syn::PathArguments::AngleBracketed(args) = &trait_seg.arguments else {
                    return None;
                };
                let target = args.args.iter().find_map(|arg| match arg {
                    syn::GenericArgument::Type(ty) if !type_contains_infer(ty) => Some(ty),
                    _ => None,
                })?;
                self.local_type_from_syn(target)
            }
            "try_into" if trait_seg.ident == "TryInto" => {
                let syn::PathArguments::AngleBracketed(args) = &trait_seg.arguments else {
                    return None;
                };
                let target = args.args.iter().find_map(|arg| match arg {
                    syn::GenericArgument::Type(ty) if !type_contains_infer(ty) => Some(ty),
                    _ => None,
                })?;
                self.local_type_from_syn(target)?
                    .wrap_with(Wrapper::Fallible)
            }
            _ => None,
        }
    }

    fn extract_conversion_ctor(&self, path: &syn::Path) -> Option<LocalType> {
        let len = path.segments.len();
        if len < 2 {
            return None;
        }
        let method = identifier(&path.segments[len - 1].ident);
        let owner_seg = &path.segments[len - 2];
        if (method == "into" && owner_seg.ident == "Into")
            || (method == "try_into" && owner_seg.ident == "TryInto")
        {
            let syn::PathArguments::AngleBracketed(args) = &owner_seg.arguments else {
                return None;
            };
            let target = args.args.iter().find_map(|arg| match arg {
                syn::GenericArgument::Type(ty) if !type_contains_infer(ty) => Some(ty),
                _ => None,
            })?;
            let base = self.local_type_from_syn(target)?;
            return if method == "try_into" {
                base.wrap_with(Wrapper::Fallible)
            } else {
                Some(base)
            };
        }
        if !matches!(method.as_str(), "from" | "try_from") {
            return None;
        }
        let mut owner_type_path = path.clone();
        owner_type_path.segments.pop();
        owner_type_path.segments.pop_punct();
        if is_map_type_ident(&owner_seg.ident) || classify_wrapper(&owner_type_path).is_some() {
            return None;
        }
        let expanded_owner = self.expand_self_path(&owner_type_path)?;
        let owner_last = expanded_owner.last()?;
        // Require a type name (uppercase start) and exclude bare trait calls `From::from` / `TryFrom::try_from`.
        if !owner_last.starts_with(|c: char| c.is_ascii_uppercase())
            || matches!(owner_last.as_str(), "From" | "TryFrom")
        {
            return None;
        }
        if let Some((def_mod, owner_name)) =
            Self::resolve_module_and_name_from(&self.module, &expanded_owner)
            && def_mod == self.module
        {
            let (def_mod, owner_name) = self.peel_local_alias_key((def_mod, owner_name));
            if let Some(Some(ret)) =
                self.local_returns
                    .get(&(def_mod, Some(owner_name), method.clone()))
            {
                return LocalType::from_type_ref(ret.clone());
            }
        }
        if expanded_owner.len() == 1 && self.is_generic(&expanded_owner[0]) {
            let bounds = self.bounds_for_generic(&expanded_owner[0]);
            let wrappers = if method == "try_from" {
                vec![Wrapper::Fallible]
            } else {
                Vec::new()
            };
            return Some(LocalType::Chain {
                root: ReceiverRoot::Type(TypeRef {
                    path: expanded_owner,
                    wrappers,
                    key: None,
                    err: None,
                    bounds,
                    is_async: false,
                }),
                steps: Vec::new(),
            });
        }
        if method == "from" {
            Some(LocalType::Direct(expanded_owner))
        } else {
            LocalType::from_type_ref(TypeRef {
                path: expanded_owner,
                wrappers: vec![Wrapper::Fallible],
                key: None,
                err: None,
                bounds: Vec::new(),
                is_async: false,
            })
        }
    }

    fn record_symbol_type(&mut self, symbol: usize, ty: &Type, is_async: bool) -> bool {
        if let Some(ty) = self.extract_type_ref(ty, GenericMode::Filter, is_async) {
            self.syntax.symbol_types.push(SymbolType {
                symbol,
                module_len: self.module.len(),
                ty,
            });
            true
        } else {
            false
        }
    }

    fn record_generic_passthrough(
        &mut self,
        symbol: usize,
        signature: &syn::Signature,
        ret_ty: &Type,
        is_async: bool,
    ) {
        if self.generics.len() <= self.generics_floor {
            return;
        }
        let mut return_wrappers = Vec::new();
        let mut ret_key = None;
        let mut ret_err = None;
        let mut ret_bounds = Vec::new();
        let mut ret_trait = false;
        let mut ret_async = is_async;
        let Some(ret_path) = self.extract_type_inner(
            ret_ty,
            GenericMode::KeepWithBounds,
            &mut return_wrappers,
            &mut ret_key,
            false,
            &mut ret_err,
            false,
            &mut ret_bounds,
            &mut ret_trait,
            &mut ret_async,
        ) else {
            return;
        };
        if ret_key.is_some()
            || ret_err.is_some()
            || ret_path.len() != 1
            || !self.is_generic(&ret_path[0])
        {
            return;
        }
        let Some(syn::FnArg::Typed(first_param)) = signature.inputs.first() else {
            return;
        };
        let mut param_wrappers = Vec::new();
        let mut param_key = None;
        let mut param_err = None;
        let mut param_bounds = Vec::new();
        let mut param_trait = false;
        let mut param_async = false;
        let Some(param_path) = self.extract_type_inner(
            &first_param.ty,
            GenericMode::KeepWithBounds,
            &mut param_wrappers,
            &mut param_key,
            false,
            &mut param_err,
            false,
            &mut param_bounds,
            &mut param_trait,
            &mut param_async,
        ) else {
            return;
        };
        if param_async
            || param_key.is_some()
            || param_err.is_some()
            || param_path.len() != 1
            || param_path[0] != ret_path[0]
        {
            return;
        }
        self.syntax.passthroughs.push(GenericPassthrough {
            symbol,
            param_wrappers,
            return_wrappers,
            is_async: ret_async,
        });
    }

    fn record_struct_fields(&mut self, owner: usize, fields: &syn::Fields) {
        match fields {
            syn::Fields::Named(named) => {
                for field in &named.named {
                    if let Some(ident) = &field.ident
                        && let Some(ty) =
                            self.extract_type_ref(&field.ty, GenericMode::FieldBounds, false)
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
                    if let Some(ty) =
                        self.extract_type_ref(&field.ty, GenericMode::FieldBounds, false)
                    {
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

    fn record_enum_fields(&mut self, owner: usize, variants: &Punctuated<syn::Variant, Token![,]>) {
        for variant in variants {
            let variant_name = identifier(&variant.ident);
            match &variant.fields {
                syn::Fields::Named(named) => {
                    for field in &named.named {
                        if let Some(ident) = &field.ident
                            && let Some(ty) =
                                self.extract_type_ref(&field.ty, GenericMode::FieldBounds, false)
                        {
                            self.syntax.fields.push(Field {
                                owner,
                                name: format!("{variant_name}::{}", identifier(ident)),
                                ty,
                            });
                        }
                    }
                }
                syn::Fields::Unnamed(unnamed) => {
                    for (index, field) in unnamed.unnamed.iter().enumerate() {
                        if let Some(ty) =
                            self.extract_type_ref(&field.ty, GenericMode::FieldBounds, false)
                        {
                            self.syntax.fields.push(Field {
                                owner,
                                name: format!("{variant_name}::{index}"),
                                ty,
                            });
                        }
                    }
                }
                syn::Fields::Unit => {}
            }
        }
    }

    fn bind_let_chain(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Let(let_expr) => {
                let val_ty = self.expr_type(&let_expr.expr);
                self.bind_refutable_with(&let_expr.pat, val_ty);
                true
            }
            Expr::Binary(bin) if matches!(bin.op, syn::BinOp::And(_)) => {
                let left = self.bind_let_chain(&bin.left);
                let right = self.bind_let_chain(&bin.right);
                left || right
            }
            Expr::Paren(paren) => self.bind_let_chain(&paren.expr),
            Expr::Group(group) => self.bind_let_chain(&group.expr),
            _ => false,
        }
    }

    fn block_tail_type(&mut self, block: &syn::Block) -> Option<LocalType> {
        let (last, init) = block.stmts.split_last()?;
        let syn::Stmt::Expr(tail, None) = last else {
            return None;
        };
        if init.iter().any(|stmt| matches!(stmt, syn::Stmt::Item(_))) {
            return None;
        }
        let has_locals = init.iter().any(|stmt| matches!(stmt, syn::Stmt::Local(_)));
        if !has_locals {
            if init
                .iter()
                .any(|stmt| !matches!(stmt, syn::Stmt::Expr(_, Some(_)) | syn::Stmt::Macro(_)))
            {
                return None;
            }
            return self.expr_type(tail);
        }
        if self.block_type_depth >= MAX_BLOCK_TYPE_DEPTH || init.len() > 32 {
            return None;
        }
        self.block_type_depth += 1;
        self.push_scope();
        for stmt in init {
            if let syn::Stmt::Local(local) = stmt {
                if matches!(local.pat, Pat::Wild(_)) {
                    continue;
                }
                let inferred = local
                    .init
                    .as_ref()
                    .and_then(|init| self.expr_type(&init.expr));
                if local
                    .init
                    .as_ref()
                    .is_some_and(|init| init.diverge.is_some())
                {
                    self.bind_refutable_with(&local.pat, inferred);
                } else {
                    self.bind(&local.pat, inferred);
                }
            }
        }
        let ty = self.expr_type(tail);
        self.pop_scope();
        self.block_type_depth -= 1;
        ty
    }

    fn is_tokio_spawn_path(&self, path: &syn::Path) -> bool {
        let Some(last) = path.segments.last() else {
            return false;
        };
        let last_name = last.ident.to_string();
        if !matches!(last_name.as_str(), "spawn" | "spawn_local") {
            return false;
        }
        if path.segments.iter().any(|s| s.ident == "tokio") {
            return true;
        }
        path.segments.len() == 1 && self.imports_from_crate("tokio", &last_name)
    }

    fn is_tokio_spawn_blocking_path(&self, path: &syn::Path) -> bool {
        let Some(last) = path.segments.last() else {
            return false;
        };
        if last.ident != "spawn_blocking" {
            return false;
        }
        if path.segments.iter().any(|s| s.ident == "tokio") {
            return true;
        }
        path.segments.len() == 1 && self.imports_from_crate("tokio", "spawn_blocking")
    }

    fn is_block_on_path(&self, path: &syn::Path) -> bool {
        path.segments
            .last()
            .is_some_and(|seg| seg.ident == "block_on")
            && path
                .segments
                .iter()
                .any(|seg| seg.ident == "futures" || seg.ident == "tokio")
    }

    fn select_future_type(&mut self, future_expr: &Expr) -> Option<LocalType> {
        let target = match unwrap_parens(future_expr) {
            Expr::MethodCall(call) if call.args.is_empty() && call.method == "fuse" => {
                &call.receiver
            }
            other => other,
        };
        self.expr_type(target)?.await_once()
    }

    fn if_then_type(&mut self, branch: &syn::ExprIf) -> Option<LocalType> {
        if !contains_expr_let(&branch.cond) {
            return self.block_tail_type(&branch.then_branch);
        }
        self.push_scope();
        let bound = self.bind_let_chain(&branch.cond);
        let ty = if bound {
            self.block_tail_type(&branch.then_branch)
        } else {
            None
        };
        self.pop_scope();
        ty
    }

    fn expr_type(&mut self, expr: &Expr) -> Option<LocalType> {
        match expr {
            Expr::Paren(paren) => self.expr_type(&paren.expr),
            Expr::Group(group) => self.expr_type(&group.expr),
            Expr::Reference(reference) => self.expr_type(&reference.expr),
            Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => {
                self.expr_type(&unary.expr)?.with_step(ReceiverStep::Deref)
            }
            Expr::Block(block) if block.label.is_none() => self.block_tail_type(&block.block),
            Expr::Unsafe(block) => self.block_tail_type(&block.block),
            Expr::Async(async_block) => {
                let output = self.block_tail_type(&async_block.block)?;
                Some(LocalType::Async {
                    output: Box::new(output),
                    fallible: false,
                })
            }
            Expr::Struct(value) => self.expand_self_path(&value.path).map(LocalType::Direct),
            Expr::Tuple(tuple)
                if !tuple.elems.is_empty() && tuple.elems.len() <= MAX_TUPLE_ARITY =>
            {
                let elems: Vec<Option<LocalType>> = tuple
                    .elems
                    .iter()
                    .map(|elem| self.expr_type(elem))
                    .collect();
                elems
                    .iter()
                    .any(Option::is_some)
                    .then_some(LocalType::Tuple(elems))
            }
            Expr::Array(array) => array
                .elems
                .first()
                .and_then(|first| self.expr_type(first))
                .and_then(|ty| ty.wrap_with(Wrapper::Collection)),
            Expr::Repeat(repeat) => self
                .expr_type(&repeat.expr)
                .and_then(|ty| ty.wrap_with(Wrapper::Collection)),
            Expr::Macro(mac) => {
                let name = mac
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|seg| identifier(&seg.ident));
                match name.as_deref() {
                    Some("vec") => {
                        if let Ok(expressions) = mac
                            .mac
                            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                        {
                            return expressions
                                .first()
                                .and_then(|first| self.expr_type(first))
                                .and_then(|ty| ty.wrap_with(Wrapper::Collection));
                        }
                        if let Ok((elem, _count)) = mac.mac.parse_body_with(
                            |input: syn::parse::ParseStream<'_>| -> syn::Result<(Expr, Expr)> {
                                let elem: Expr = input.parse()?;
                                let _: Token![;] = input.parse()?;
                                let count: Expr = input.parse()?;
                                if !input.is_empty() {
                                    return Err(input.error("unexpected trailing tokens in vec!"));
                                }
                                Ok((elem, count))
                            },
                        ) {
                            return self
                                .expr_type(&elem)
                                .and_then(|ty| ty.wrap_with(Wrapper::Collection));
                        }
                        None
                    }
                    Some("join") => {
                        let expressions = mac
                            .mac
                            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                            .ok()?;
                        if expressions.is_empty() || expressions.len() > MAX_TUPLE_ARITY {
                            return None;
                        }
                        let elems: Vec<Option<LocalType>> = expressions
                            .iter()
                            .map(|expr| self.expr_type(expr).and_then(LocalType::await_once))
                            .collect();
                        elems
                            .iter()
                            .any(Option::is_some)
                            .then_some(LocalType::Tuple(elems))
                    }
                    Some("try_join") => {
                        let expressions = mac
                            .mac
                            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                            .ok()?;
                        if expressions.is_empty() || expressions.len() > MAX_TUPLE_ARITY {
                            return None;
                        }
                        let elems: Vec<Option<LocalType>> = expressions
                            .iter()
                            .map(|expr| {
                                self.expr_type(expr)
                                    .and_then(LocalType::await_once)
                                    .and_then(LocalType::unwrap_once)
                            })
                            .collect();
                        elems
                            .iter()
                            .any(Option::is_some)
                            .then_some(LocalType::FallibleTuple(elems))
                    }
                    Some("select" | "select_biased") => {
                        let arms = mac.mac.parse_body_with(parse_select_macro).ok()?;
                        let mut agreed: Option<LocalType> = None;
                        for arm in &arms {
                            if expr_diverges(&arm.body) {
                                continue;
                            }
                            let arm_ty = if let (Some(pat), Some(fut)) = (&arm.pat, &arm.future) {
                                let fut_ty = self.select_future_type(fut);
                                self.push_scope();
                                self.bind_refutable_with(pat, fut_ty);
                                let ty = self.expr_type(&arm.body);
                                self.pop_scope();
                                ty
                            } else {
                                self.expr_type(&arm.body)
                            };
                            let arm_ty = arm_ty?;
                            match &agreed {
                                Some(prev) if prev != &arm_ty => return None,
                                None => agreed = Some(arm_ty),
                                Some(_) => {}
                            }
                        }
                        agreed
                    }
                    Some("cfg_if") => {
                        let branches = mac.mac.parse_body_with(parse_cfg_if_blocks).ok()?;
                        let mut agreed: Option<LocalType> = None;
                        for block in &branches {
                            if block_diverges(block) {
                                continue;
                            }
                            let ty = self.block_tail_type(block)?;
                            match &agreed {
                                Some(prev) if prev != &ty => return None,
                                None => agreed = Some(ty),
                                Some(_) => {}
                            }
                        }
                        agreed
                    }
                    _ => None,
                }
            }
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
                    let last = path.path.segments.last()?;
                    let method_name = identifier(&last.ident);
                    if call.args.len() == 1
                        && let Some(conv) =
                            self.extract_conversion_qself_type(qself, &path.path, &method_name)
                    {
                        return Some(conv);
                    }
                    let owner =
                        self.extract_type_ref(&qself.ty, GenericMode::KeepWithBounds, false)?;
                    if !owner.wrappers.is_empty() || owner.key.is_some() {
                        return None;
                    }
                    let mut full = owner.path;
                    full.push(method_name);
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
                if call.args.len() == 1 && self.is_tokio_spawn_path(&path.path) {
                    let output = self.expr_type(&call.args[0])?.await_once()?;
                    return Some(LocalType::Async {
                        output: Box::new(output),
                        fallible: true,
                    });
                }
                if call.args.len() == 1 && self.is_tokio_spawn_blocking_path(&path.path) {
                    let closure = expr_closure(&call.args[0])?;
                    if !closure.inputs.is_empty() {
                        return None;
                    }
                    let output = self.expr_type(&closure.body)?;
                    return Some(LocalType::Async {
                        output: Box::new(output),
                        fallible: true,
                    });
                }
                if call.args.len() == 1 && self.is_block_on_path(&path.path) {
                    return self.expr_type(&call.args[0])?.await_once();
                }
                if let Some(ctor) = classify_transparent_ctor(&path.path, call.args.len()) {
                    let resolved = match ctor {
                        TransparentCtor::Wrap(wrapper) => self
                            .expr_type(&call.args[0])
                            .and_then(|ty| ty.wrap_with(wrapper)),
                        TransparentCtor::Wrap2(outer, inner) => self
                            .expr_type(&call.args[0])
                            .and_then(|ty| ty.wrap_with(inner))
                            .and_then(|ty| ty.wrap_with(outer)),
                        TransparentCtor::Identity => self.expr_type(&call.args[0]),
                        TransparentCtor::DerefUnwrap => self
                            .expr_type(&call.args[0])
                            .and_then(|ty| ty.with_step(ReceiverStep::Deref)),
                        TransparentCtor::LazyInit => expr_closure(&call.args[0])
                            .filter(|closure| closure.inputs.is_empty())
                            .and_then(|closure| self.expr_type(&closure.body))
                            .and_then(|ty| ty.wrap_with(Wrapper::Guard)),
                    };
                    if resolved.is_some() {
                        return resolved;
                    }
                    return self.extract_turbofish_wrapper_ctor(&path.path);
                }
                if let Some(turbofish_ty) = self.extract_turbofish_wrapper_ctor(&path.path) {
                    return Some(turbofish_ty);
                }
                if call.args.len() == 1
                    && let Some(conv_ty) = self.extract_conversion_ctor(&path.path)
                {
                    return Some(conv_ty);
                }
                let expanded = self.expand_self_path(&path.path)?;
                let maybe_passthrough_call = !call.args.is_empty()
                    && self.call_arg_depth < MAX_CALL_ARG_DEPTH
                    && expanded
                        .last()
                        .is_some_and(|seg| !seg.starts_with(|c: char| c.is_ascii_uppercase()));
                if maybe_passthrough_call {
                    self.call_arg_depth += 1;
                    let arg0 = self.expr_type(&call.args[0]);
                    self.call_arg_depth -= 1;
                    if let Some(arg_expr) = arg0.and_then(LocalType::into_expr) {
                        return Some(LocalType::Chain {
                            root: ReceiverRoot::CallWithArg {
                                path: expanded,
                                arg: Box::new(arg_expr),
                            },
                            steps: Vec::new(),
                        });
                    }
                }
                Some(LocalType::Chain {
                    root: ReceiverRoot::Call(expanded),
                    steps: Vec::new(),
                })
            }
            Expr::Cast(cast) if !type_contains_infer(&cast.ty) => {
                self.local_type_from_syn(&cast.ty)
            }
            Expr::Try(tried) => self.expr_type(&tried.expr)?.unwrap_once(),
            Expr::Await(awaited) => self.expr_type(&awaited.base)?.await_once(),
            Expr::Index(index) => {
                let base = self.expr_type(&index.expr)?;
                if matches!(unwrap_parens(&index.index), Expr::Range(_)) {
                    Some(base)
                } else {
                    base.with_step(ReceiverStep::Index)
                }
            }
            Expr::Field(field) => {
                let base = self.expr_type(&field.base)?;
                if let LocalType::Tuple(elems) = base {
                    return match &field.member {
                        syn::Member::Unnamed(index) => {
                            elems.get(index.index as usize).cloned().flatten()
                        }
                        syn::Member::Named(_) => None,
                    };
                }
                let name = match &field.member {
                    syn::Member::Named(ident) => identifier(ident),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                base.with_step(ReceiverStep::Field(name))
            }
            Expr::MethodCall(call) => {
                let method = identifier(&call.method);
                if let Some(recv) = self.expr_type(&call.receiver) {
                    if let LocalType::FallibleTuple(elems) = recv {
                        return match method.as_str() {
                            "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
                            | "unwrap_or_default" | "unwrap_unchecked" => {
                                Some(LocalType::Tuple(elems))
                            }
                            _ => None,
                        };
                    }
                    if matches!(recv, LocalType::Async { .. }) {
                        return if call.args.is_empty()
                            && matches!(method.as_str(), "fuse" | "boxed" | "boxed_local")
                        {
                            Some(recv)
                        } else {
                            None
                        };
                    }
                    if matches!(
                        method.as_str(),
                        "map" | "and_then" | "filter_map" | "flat_map"
                    ) && call.args.len() == 1
                        && let Some(closure) = expr_closure(&call.args[0])
                        && closure.inputs.len() == 1
                        && let Some(kind) = manifest_combinator_kind(&recv)
                    {
                        let param_ty = recv.clone().with_step(ReceiverStep::ClosureItem);
                        self.push_scope();
                        self.bind(&closure.inputs[0], param_ty);
                        let body_ty = self.expr_type(&closure.body);
                        self.pop_scope();
                        let body_ty = body_ty?;
                        return match (method.as_str(), kind) {
                            ("and_then", _) => Some(body_ty),
                            ("filter_map", _) => body_ty
                                .unwrap_once()
                                .and_then(|t| t.wrap_with(Wrapper::Iter)),
                            ("flat_map", _) => body_ty
                                .with_step(ReceiverStep::IterElem)
                                .and_then(|t| t.wrap_with(Wrapper::Iter)),
                            ("map", CombinatorKind::Iter) => body_ty.wrap_with(Wrapper::Iter),
                            ("map", CombinatorKind::Fallible) => {
                                body_ty.wrap_with(Wrapper::Fallible)
                            }
                            _ => None,
                        };
                    }
                    if method == "collect"
                        && let Some(turbofish) = &call.turbofish
                        && let Some(syn::GenericArgument::Type(target_ty)) = turbofish.args.first()
                        && !type_contains_infer(target_ty)
                        && let Some(explicit) = self.local_type_from_syn(target_ty)
                    {
                        return Some(explicit);
                    }
                    return recv.with_step(ReceiverStep::Method(method));
                }
                match method.as_str() {
                    "block_on"
                        if call.args.len() == 1
                            && matches!(unwrap_parens(&call.args[0]), Expr::Async(_)) =>
                    {
                        self.expr_type(&call.args[0])?.await_once()
                    }
                    "get_or_init" | "get_or_insert_with" | "or_insert_with"
                        if call.args.len() == 1 =>
                    {
                        let closure = expr_closure(&call.args[0])?;
                        if closure.inputs.is_empty() {
                            self.expr_type(&closure.body)
                        } else {
                            None
                        }
                    }
                    "get_or_insert" | "or_insert" if call.args.len() == 1 => {
                        self.expr_type(&call.args[0])
                    }
                    _ => None,
                }
            }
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
        self.router_local_starts.push(self.router_locals.len());
        self.route_scope_local_starts
            .push(self.route_scope_locals.len());
        self.local_str_lit_starts.push(self.local_str_lits.len());
    }

    fn pop_scope(&mut self) {
        let start = self.scope_starts.pop().unwrap_or(0);
        self.locals.truncate(start);
        let rstart = self.router_local_starts.pop().unwrap_or(0);
        self.router_locals.truncate(rstart);
        let sstart = self.route_scope_local_starts.pop().unwrap_or(0);
        self.route_scope_locals.truncate(sstart);
        let lstart = self.local_str_lit_starts.pop().unwrap_or(0);
        self.local_str_lits.truncate(lstart);
    }

    fn slice_elem_type(&self, ty: &LocalType) -> Option<LocalType> {
        match ty {
            LocalType::Tuple(_) | LocalType::FallibleTuple(_) | LocalType::Async { .. } => None,
            LocalType::Direct(_) => ty.clone().with_step(ReceiverStep::Index),
            LocalType::Chain { root, steps } => {
                if steps.is_empty()
                    && let ReceiverRoot::Type(tr) = root
                    && !tr.is_async
                {
                    let mut idx = 0;
                    while idx < tr.wrappers.len() && tr.wrappers[idx].is_auto_deref() {
                        idx += 1;
                    }
                    if tr.wrappers.get(idx) == Some(&Wrapper::Collection) {
                        let mut inner = tr.clone();
                        inner.wrappers.drain(..=idx);
                        return LocalType::from_type_ref(inner);
                    }
                    return None;
                }
                if steps.last() == Some(&ReceiverStep::Wrap(Wrapper::Collection)) {
                    let mut trimmed = steps.clone();
                    trimmed.pop();
                    return Some(LocalType::Chain {
                        root: root.clone(),
                        steps: trimmed,
                    });
                }
                ty.clone().with_step(ReceiverStep::Index)
            }
        }
    }

    fn scrutinee_is_local_enum_with_variant(
        &self,
        scrutinee: Option<&LocalType>,
        variant: &str,
    ) -> bool {
        let Some(scrutinee) = scrutinee else {
            return false;
        };
        let Some(tr) = self.resolve_local_type_in_file(scrutinee) else {
            return false;
        };
        let tr = self.peel_local_type_aliases(tr);
        if !tr.wrappers.is_empty() || tr.is_async || tr.path.is_empty() {
            return false;
        }
        matches!(
            self.lookup_local_enum_variant(&tr.path, variant),
            Some(ResolvedVariant::SameModule(_) | ResolvedVariant::OtherModule(_))
        )
    }

    fn pat_self_type(&self, pat: &Pat) -> Option<LocalType> {
        match pat {
            Pat::Paren(p) => self.pat_self_type(&p.pat),
            Pat::Reference(r) => self.pat_self_type(&r.pat),
            Pat::Type(t) => self.local_type_from_syn(&t.ty),
            Pat::Ident(b) => b
                .subpat
                .as_ref()
                .and_then(|(_, sub)| self.pat_self_type(sub)),
            Pat::TupleStruct(ts) => {
                let parts = self.expand_self_path(&ts.path)?;
                if parts.len() >= 2 {
                    if self.lookup_local_struct(&parts).is_some() {
                        return Some(LocalType::Direct(parts));
                    }
                    let (variant, enum_path) = parts.split_last()?;
                    if self.lookup_local_enum_variant(enum_path, variant).is_some() {
                        return Some(LocalType::Direct(enum_path.to_vec()));
                    }
                    None
                } else if self.lookup_local_struct(&parts).is_some() {
                    Some(LocalType::Direct(parts))
                } else {
                    None
                }
            }
            Pat::Struct(st) => {
                let parts = self.expand_self_path(&st.path)?;
                if parts.len() >= 2 {
                    if self.lookup_local_struct(&parts).is_some() {
                        return Some(LocalType::Direct(parts));
                    }
                    let (variant, enum_path) = parts.split_last()?;
                    if self.lookup_local_enum_variant(enum_path, variant).is_some() {
                        return Some(LocalType::Direct(enum_path.to_vec()));
                    }
                    None
                } else if self.lookup_local_struct(&parts).is_some() {
                    Some(LocalType::Direct(parts))
                } else {
                    None
                }
            }
            Pat::Or(or) => {
                let mut agreed: Option<LocalType> = None;
                for case in &or.cases {
                    let case_ty = self.pat_self_type(case)?;
                    match &agreed {
                        None => agreed = Some(case_ty),
                        Some(prev) if prev == &case_ty => {}
                        Some(_) => return None,
                    }
                }
                agreed
            }
            _ => None,
        }
    }

    fn bind_tuple_elems_from_refs(
        &mut self,
        elems: &Punctuated<Pat, Token![,]>,
        fields: &[Option<TypeRef>],
    ) {
        let rest_pos = elems.iter().position(|p| matches!(p, Pat::Rest(_)));
        let total = fields.len();
        let pat_len = elems.len();
        for (idx, item) in elems.iter().enumerate() {
            if matches!(item, Pat::Rest(_)) {
                continue;
            }
            let field_idx = match rest_pos {
                Some(rp) if idx > rp => total.checked_sub(pat_len - idx),
                _ => Some(idx),
            };
            let field_ty = field_idx
                .and_then(|i| fields.get(i))
                .and_then(|opt| opt.as_ref())
                .cloned()
                .and_then(LocalType::from_type_ref);
            self.bind(item, field_ty);
        }
    }

    fn bind_tuple_elems_deferred(
        &mut self,
        elems: &Punctuated<Pat, Token![,]>,
        base: Option<LocalType>,
        prefix: Option<&str>,
    ) {
        let rest_pos = elems.iter().position(|p| matches!(p, Pat::Rest(_)));
        for (idx, item) in elems.iter().enumerate() {
            if matches!(item, Pat::Rest(_)) {
                continue;
            }
            let after_rest = rest_pos.is_some_and(|rp| idx > rp);
            let field_ty = if after_rest {
                None
            } else {
                let step_name = match prefix {
                    Some(p) => format!("{p}::{idx}"),
                    None => idx.to_string(),
                };
                base.clone()
                    .and_then(|b| b.with_step(ReceiverStep::Field(step_name)))
            };
            self.bind(item, field_ty);
        }
    }

    fn bind_pat_tuple_struct(&mut self, tuple: &syn::PatTupleStruct, ty: Option<LocalType>) {
        let Some(parts) = self.expand_self_path(&tuple.path) else {
            tuple.elems.iter().for_each(|item| self.bind(item, None));
            return;
        };
        if tuple.elems.len() == 1 && !matches!(tuple.elems[0], Pat::Rest(_)) {
            if is_some_or_ok_path(&tuple.path)
                && (tuple.path.segments.len() >= 2
                    || !self.scrutinee_is_local_enum_with_variant(ty.as_ref(), &parts[0]))
            {
                let inner = ty.and_then(LocalType::unwrap_once);
                self.bind(&tuple.elems[0], inner);
                return;
            }
            if is_err_path(&tuple.path)
                && (tuple.path.segments.len() >= 2
                    || !self.scrutinee_is_local_enum_with_variant(ty.as_ref(), &parts[0]))
            {
                let inner = ty.and_then(LocalType::unwrap_err_once);
                self.bind(&tuple.elems[0], inner);
                return;
            }
        }
        if parts.len() >= 2 {
            match self.lookup_local_struct(&parts) {
                Some(ResolvedStruct::SameModule(info)) => {
                    let fields = info.unnamed.clone();
                    self.bind_tuple_elems_from_refs(&tuple.elems, &fields);
                    return;
                }
                Some(ResolvedStruct::OtherModule(rel_path)) => {
                    self.bind_tuple_elems_deferred(
                        &tuple.elems,
                        Some(LocalType::Direct(rel_path)),
                        None,
                    );
                    return;
                }
                None => {}
            }
            let (variant, enum_path) = parts.split_last().unwrap();
            match self.lookup_local_enum_variant(enum_path, variant) {
                Some(ResolvedVariant::SameModule(LocalVariantFields::Tuple(fields))) => {
                    let fields = fields.clone();
                    self.bind_tuple_elems_from_refs(&tuple.elems, &fields);
                }
                Some(ResolvedVariant::SameModule(_) | ResolvedVariant::Ambiguous) => {
                    tuple.elems.iter().for_each(|item| self.bind(item, None));
                }
                Some(ResolvedVariant::OtherModule(rel_variant)) => {
                    self.bind_tuple_elems_deferred(
                        &tuple.elems,
                        Some(LocalType::Direct(rel_variant)),
                        None,
                    );
                }
                None => {
                    self.bind_tuple_elems_deferred(
                        &tuple.elems,
                        Some(LocalType::Direct(parts)),
                        None,
                    );
                }
            }
        } else {
            let name = parts[0].clone();
            match self.lookup_local_struct(&parts) {
                Some(ResolvedStruct::SameModule(info)) => {
                    let fields = info.unnamed.clone();
                    self.bind_tuple_elems_from_refs(&tuple.elems, &fields);
                    return;
                }
                Some(ResolvedStruct::OtherModule(rel_path)) => {
                    self.bind_tuple_elems_deferred(
                        &tuple.elems,
                        Some(LocalType::Direct(rel_path)),
                        None,
                    );
                    return;
                }
                None => {}
            }
            match self.lookup_unqualified_enum_variant(&name, ty.as_ref()) {
                Some(ResolvedVariant::SameModule(LocalVariantFields::Tuple(fields))) => {
                    let fields = fields.clone();
                    self.bind_tuple_elems_from_refs(&tuple.elems, &fields);
                }
                Some(ResolvedVariant::SameModule(_) | ResolvedVariant::Ambiguous) => {
                    tuple.elems.iter().for_each(|item| self.bind(item, None));
                }
                Some(ResolvedVariant::OtherModule(rel_variant)) => {
                    self.bind_tuple_elems_deferred(
                        &tuple.elems,
                        Some(LocalType::Direct(rel_variant)),
                        None,
                    );
                }
                None => {
                    if self.refutable && ty.is_some() {
                        self.bind_tuple_elems_deferred(&tuple.elems, ty, Some(&name));
                    } else {
                        self.bind_tuple_elems_deferred(
                            &tuple.elems,
                            Some(LocalType::Direct(parts)),
                            None,
                        );
                    }
                }
            }
        }
    }

    fn bind_struct_fields_deferred(
        &mut self,
        fields: &Punctuated<syn::FieldPat, Token![,]>,
        base: Option<LocalType>,
        prefix: Option<&str>,
    ) {
        for field in fields {
            let fname = member_name(&field.member);
            let step_name = match prefix {
                Some(p) => format!("{p}::{fname}"),
                None => fname,
            };
            let field_ty = base
                .clone()
                .and_then(|b| b.with_step(ReceiverStep::Field(step_name)));
            self.bind(&field.pat, field_ty);
        }
    }

    fn bind_pat_struct(&mut self, record: &syn::PatStruct, ty: Option<LocalType>) {
        let Some(parts) = self.expand_self_path(&record.path) else {
            record
                .fields
                .iter()
                .for_each(|field| self.bind(&field.pat, None));
            return;
        };
        if parts.len() >= 2 {
            match self.lookup_local_struct(&parts) {
                Some(ResolvedStruct::SameModule(info)) => {
                    let resolved: Vec<Option<LocalType>> = record
                        .fields
                        .iter()
                        .map(|f| {
                            info.field(&member_name(&f.member))
                                .cloned()
                                .and_then(LocalType::from_type_ref)
                        })
                        .collect();
                    for (field, field_ty) in record.fields.iter().zip(resolved) {
                        self.bind(&field.pat, field_ty);
                    }
                    return;
                }
                Some(ResolvedStruct::OtherModule(rel_path)) => {
                    self.bind_struct_fields_deferred(
                        &record.fields,
                        Some(LocalType::Direct(rel_path)),
                        None,
                    );
                    return;
                }
                None => {}
            }
            let (variant, enum_path) = parts.split_last().unwrap();
            match self.lookup_local_enum_variant(enum_path, variant) {
                Some(ResolvedVariant::SameModule(vfields)) => {
                    let resolved: Vec<Option<LocalType>> = record
                        .fields
                        .iter()
                        .map(|f| {
                            vfields
                                .field(&member_name(&f.member))
                                .cloned()
                                .and_then(LocalType::from_type_ref)
                        })
                        .collect();
                    for (field, field_ty) in record.fields.iter().zip(resolved) {
                        self.bind(&field.pat, field_ty);
                    }
                }
                Some(ResolvedVariant::Ambiguous) => {
                    record
                        .fields
                        .iter()
                        .for_each(|field| self.bind(&field.pat, None));
                }
                Some(ResolvedVariant::OtherModule(rel_variant)) => {
                    self.bind_struct_fields_deferred(
                        &record.fields,
                        Some(LocalType::Direct(rel_variant)),
                        None,
                    );
                }
                None => {
                    self.bind_struct_fields_deferred(
                        &record.fields,
                        Some(LocalType::Direct(parts)),
                        None,
                    );
                }
            }
        } else {
            let name = parts[0].clone();
            match self.lookup_local_struct(&parts) {
                Some(ResolvedStruct::SameModule(info)) => {
                    let resolved: Vec<Option<LocalType>> = record
                        .fields
                        .iter()
                        .map(|f| {
                            info.field(&member_name(&f.member))
                                .cloned()
                                .and_then(LocalType::from_type_ref)
                        })
                        .collect();
                    for (field, field_ty) in record.fields.iter().zip(resolved) {
                        self.bind(&field.pat, field_ty);
                    }
                    return;
                }
                Some(ResolvedStruct::OtherModule(rel_path)) => {
                    self.bind_struct_fields_deferred(
                        &record.fields,
                        Some(LocalType::Direct(rel_path)),
                        None,
                    );
                    return;
                }
                None => {}
            }
            match self.lookup_unqualified_enum_variant(&name, ty.as_ref()) {
                Some(ResolvedVariant::SameModule(vfields)) => {
                    let resolved: Vec<Option<LocalType>> = record
                        .fields
                        .iter()
                        .map(|f| {
                            vfields
                                .field(&member_name(&f.member))
                                .cloned()
                                .and_then(LocalType::from_type_ref)
                        })
                        .collect();
                    for (field, field_ty) in record.fields.iter().zip(resolved) {
                        self.bind(&field.pat, field_ty);
                    }
                }
                Some(ResolvedVariant::Ambiguous) => {
                    record
                        .fields
                        .iter()
                        .for_each(|field| self.bind(&field.pat, None));
                }
                Some(ResolvedVariant::OtherModule(rel_variant)) => {
                    self.bind_struct_fields_deferred(
                        &record.fields,
                        Some(LocalType::Direct(rel_variant)),
                        None,
                    );
                }
                None => {
                    if self.refutable && ty.is_some() {
                        self.bind_struct_fields_deferred(&record.fields, ty, Some(&name));
                    } else {
                        self.bind_struct_fields_deferred(
                            &record.fields,
                            Some(LocalType::Direct(parts)),
                            None,
                        );
                    }
                }
            }
        }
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
                        let outer_ty = ty.clone().or_else(|| self.pat_self_type(subpat));
                        self.locals.push((name, outer_ty));
                        self.bind(subpat, ty);
                    } else {
                        self.locals.push((name, ty));
                    }
                } else if let Some((_, subpat)) = &binding.subpat {
                    self.bind(subpat, ty);
                }
            }
            Pat::Type(annotated) => {
                let annotated_ty = if type_contains_infer(&annotated.ty) {
                    self.local_type_from_syn(&annotated.ty).or(ty)
                } else {
                    self.local_type_from_syn(&annotated.ty)
                };
                self.bind(&annotated.pat, annotated_ty);
            }
            Pat::Tuple(tuple) => {
                let rest_pos = tuple.elems.iter().position(|p| matches!(p, Pat::Rest(_)));
                if let Some(LocalType::Tuple(elems)) = ty {
                    let total = elems.len();
                    let pat_len = tuple.elems.len();
                    for (idx, item) in tuple.elems.iter().enumerate() {
                        if matches!(item, Pat::Rest(_)) {
                            continue;
                        }
                        let elem_idx = match rest_pos {
                            Some(rp) if idx > rp => total.checked_sub(pat_len - idx),
                            _ => Some(idx),
                        };
                        let elem_ty = elem_idx.and_then(|i| elems.get(i)).cloned().flatten();
                        self.bind(item, elem_ty);
                    }
                } else {
                    for (idx, item) in tuple.elems.iter().enumerate() {
                        if matches!(item, Pat::Rest(_)) {
                            continue;
                        }
                        let after_rest = rest_pos.is_some_and(|rp| idx > rp);
                        let elem_ty = if !after_rest && idx <= 1 {
                            ty.clone()
                                .and_then(|t| t.with_step(ReceiverStep::TupleField(idx as u8)))
                        } else {
                            None
                        };
                        self.bind(item, elem_ty);
                    }
                }
            }
            Pat::TupleStruct(tuple) => self.bind_pat_tuple_struct(tuple, ty),
            Pat::Struct(record) => self.bind_pat_struct(record, ty),
            Pat::Slice(slice) => {
                let elem_ty = ty.as_ref().and_then(|t| self.slice_elem_type(t));
                for item in &slice.elems {
                    match item {
                        Pat::Rest(_) => {}
                        Pat::Ident(binding)
                            if binding
                                .subpat
                                .as_ref()
                                .is_some_and(|(_, sub)| matches!(sub.as_ref(), Pat::Rest(_))) =>
                        {
                            self.bind(item, ty.clone());
                        }
                        _ => self.bind(item, elem_ty.clone()),
                    }
                }
            }
            Pat::Or(alternatives) => {
                if alternatives.cases.is_empty() {
                    return;
                }
                if self.scope_starts.is_empty() {
                    for case in &alternatives.cases {
                        self.bind(case, ty.clone());
                    }
                    return;
                }
                let base = self.locals.len();
                let mut branch_bindings: Vec<Vec<(String, Option<LocalType>)>> =
                    Vec::with_capacity(alternatives.cases.len());
                for case in &alternatives.cases {
                    self.bind(case, ty.clone());
                    branch_bindings.push(self.locals.split_off(base));
                }
                let mut seen_names: Vec<String> = Vec::new();
                for branch in &branch_bindings {
                    for (name, _) in branch {
                        if !seen_names.contains(name) {
                            seen_names.push(name.clone());
                        }
                    }
                }
                for name in seen_names {
                    let mut agreed: Option<Option<LocalType>> = None;
                    let mut in_all = true;
                    for branch in &branch_bindings {
                        let Some((_, branch_ty)) = branch.iter().rev().find(|(n, _)| n == &name)
                        else {
                            in_all = false;
                            break;
                        };
                        let Some(branch_ty) = branch_ty else {
                            agreed = Some(None);
                            break;
                        };
                        match &agreed {
                            None => agreed = Some(Some(branch_ty.clone())),
                            Some(Some(prev)) if prev == branch_ty => {}
                            Some(_) => {
                                agreed = Some(None);
                                break;
                            }
                        }
                    }
                    let final_ty = if in_all { agreed.flatten() } else { None };
                    self.locals.push((name, final_ty));
                }
            }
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
                let is_async = signature.asyncness.is_some();
                if !this.record_symbol_type(symbol, ty, is_async) {
                    this.record_generic_passthrough(symbol, signature, ty, is_async);
                }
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

    fn visit_expr_closure_with(
        &mut self,
        closure: &syn::ExprClosure,
        inferred_inputs: &[Option<LocalType>],
    ) {
        for attr in &closure.attrs {
            self.visit_attribute(attr);
        }
        self.push_scope();
        for (idx, input) in closure.inputs.iter().enumerate() {
            self.visit_pat(input);
            let inferred = inferred_inputs.get(idx).cloned().flatten();
            self.bind(input, inferred);
        }
        if let syn::ReturnType::Type(_, ty) = &closure.output {
            self.visit_type(ty);
        }
        self.visit_expr(&closure.body);
        self.pop_scope();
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

    fn combined_route_prefix_with(&self, extra: Option<&str>) -> String {
        let mut out = self.combined_route_prefix();
        if let Some(part) = extra {
            let trimmed = part.trim().trim_matches('/');
            if !trimmed.is_empty() {
                out.push('/');
                out.push_str(trimmed);
            }
        }
        out
    }

    fn push_route(&mut self, route: RustRoute) {
        let idx = self.syntax.routes.len();
        self.syntax.routes.push(route);
        self.superseded_routes.push(false);
        if let Some(sym) = self.symbol {
            self.fn_route_indices.entry(sym).or_default().push(idx);
        }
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
                self.push_route(RustRoute {
                    method: None,
                    path: normalized,
                    handler: RouteHandler::Symbol(symbol),
                });
            } else {
                for method in methods {
                    self.push_route(RustRoute {
                        method: Some(method),
                        path: normalized.clone(),
                        handler: RouteHandler::Symbol(symbol),
                    });
                }
            }
        }
    }

    fn record_routes_for_path(
        &mut self,
        extra_prefix: Option<&str>,
        raw_path: &str,
        router_expr: &Expr,
    ) {
        let prefix = self.combined_route_prefix_with(extra_prefix);
        let Some(normalized) = join_route_paths(&prefix, raw_path) else {
            return;
        };
        let mut pairs = Vec::new();
        extract_route_handlers(router_expr, &mut pairs);
        for (method, path) in pairs {
            let Some(expanded) = self.expand_self_parts(path) else {
                continue;
            };
            self.push_route(RustRoute {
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

    fn receiver_route_base(&self, mut expr: &Expr) -> Option<ReceiverRouteBase> {
        for _ in 0..32 {
            match unwrap_parens(expr) {
                Expr::MethodCall(call) => {
                    expr = &call.receiver;
                }
                Expr::Call(call) => {
                    let Expr::Path(func) = call.func.as_ref() else {
                        return None;
                    };
                    if func.qself.is_some() || call.args.len() != 1 {
                        return None;
                    }
                    let path_arg = expr_str_lit(&call.args[0])?;
                    let segs = &func.path.segments;
                    let last = segs.last()?.ident.to_string();
                    let prev = (segs.len() >= 2).then(|| segs[segs.len() - 2].ident.to_string());
                    return match (prev.as_deref(), last.as_str()) {
                        (Some("web") | None, "scope") | (Some("Scope"), "new") => {
                            Some(ReceiverRouteBase::Scope(path_arg))
                        }
                        (Some("web") | None, "resource") | (Some("Resource"), "new") => {
                            Some(ReceiverRouteBase::Resource(path_arg))
                        }
                        _ => None,
                    };
                }
                Expr::Path(path) if path.qself.is_none() => {
                    let ident = path.path.get_ident()?;
                    let name = identifier(ident);
                    return self
                        .route_scope_locals
                        .iter()
                        .rev()
                        .find(|(local, _)| local == &name)
                        .map(|(_, base)| base.clone());
                }
                _ => return None,
            }
        }
        None
    }

    fn try_apply_local_router_mount(&mut self, arg: &Expr, full_prefix: &str) -> bool {
        let base = unwrap_router_modifiers(arg);
        let Expr::Path(path) = base else {
            return false;
        };
        if path.qself.is_some() {
            return false;
        }
        let Some(ident) = path.path.get_ident() else {
            return false;
        };
        let name = identifier(ident);
        let Some((_, routes, indices)) = self
            .router_locals
            .iter()
            .rev()
            .find(|(local, _, _)| local == &name)
            .cloned()
        else {
            return false;
        };
        for idx in indices {
            if let Some(slot) = self.superseded_routes.get_mut(idx) {
                *slot = true;
            }
        }
        for route in routes {
            let Some(path) = join_route_paths(full_prefix, &route.path) else {
                continue;
            };
            self.push_route(RustRoute {
                method: route.method,
                path,
                handler: route.handler,
            });
        }
        true
    }

    fn try_record_deferred_mount(&mut self, arg: &Expr, full_prefix: &str) {
        let base = unwrap_router_modifiers(arg);
        let target_path = match base {
            Expr::Path(path) if path.qself.is_none() => self.expand_self_path(&path.path),
            Expr::Call(call) => {
                if let Expr::Path(func) = call.func.as_ref()
                    && func.qself.is_none()
                    && let Some(last) = func.path.segments.last()
                    && !matches!(
                        last.ident.to_string().as_str(),
                        "new" | "scope" | "resource" | "default"
                    )
                {
                    self.expand_self_path(&func.path)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(target_path) = target_path else {
            return;
        };
        self.deferred_mounts.push(DeferredMount {
            prefix: full_prefix.to_owned(),
            module: self.module.clone(),
            target_path,
            caller: self.symbol,
        });
    }

    fn visit_mounted_router_arg(&mut self, arg: &Expr, mount_prefix: &str) {
        let pushed = !mount_prefix.is_empty();
        if pushed {
            self.route_prefixes.push(mount_prefix.to_owned());
        }
        let full_prefix = self.combined_route_prefix();
        if !self.try_apply_local_router_mount(arg, &full_prefix) {
            self.try_record_deferred_mount(arg, &full_prefix);
        }
        self.visit_expr(arg);
        if pushed {
            self.route_prefixes.pop();
        }
    }

    fn finalize_routes(&mut self) {
        if !self.deferred_mounts.is_empty() {
            let resolved_targets: Vec<Option<usize>> = self
                .deferred_mounts
                .iter()
                .map(|m| {
                    let (def_mod, name) =
                        Self::resolve_module_and_name_from(&m.module, &m.target_path)?;
                    self.local_fns.get(&(def_mod, name)).copied().flatten()
                })
                .collect();
            let mut expanded = vec![false; self.deferred_mounts.len()];
            for _ in 0..4 {
                let mut ready = Vec::new();
                for (idx, target) in resolved_targets.iter().enumerate() {
                    if expanded[idx] {
                        continue;
                    }
                    let Some(target_sym) = *target else {
                        expanded[idx] = true;
                        continue;
                    };
                    if self.deferred_mounts[idx].caller == Some(target_sym) {
                        expanded[idx] = true;
                        continue;
                    }
                    let target_has_pending = self
                        .deferred_mounts
                        .iter()
                        .enumerate()
                        .any(|(j, other)| !expanded[j] && other.caller == Some(target_sym));
                    if !target_has_pending {
                        ready.push((idx, target_sym));
                    }
                }
                if ready.is_empty() {
                    break;
                }
                let mut snapshots: HashMap<usize, (Vec<RustRoute>, Vec<usize>)> = HashMap::new();
                for &(_, target_sym) in &ready {
                    snapshots.entry(target_sym).or_insert_with(|| {
                        let indices: Vec<usize> = self
                            .fn_route_indices
                            .get(&target_sym)
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|&i| !self.superseded_routes.get(i).copied().unwrap_or(false))
                            .collect();
                        let routes = indices
                            .iter()
                            .map(|&i| self.syntax.routes[i].clone())
                            .collect();
                        (routes, indices)
                    });
                }
                for &(idx, target_sym) in &ready {
                    expanded[idx] = true;
                    let mount = self.deferred_mounts[idx].clone();
                    let Some((routes, orig_indices)) = snapshots.get(&target_sym) else {
                        continue;
                    };
                    if routes.is_empty() {
                        continue;
                    }
                    for &orig in orig_indices {
                        if let Some(slot) = self.superseded_routes.get_mut(orig) {
                            *slot = true;
                        }
                    }
                    for route in routes {
                        let Some(path) = join_route_paths(&mount.prefix, &route.path) else {
                            continue;
                        };
                        let new_idx = self.syntax.routes.len();
                        self.syntax.routes.push(RustRoute {
                            method: route.method,
                            path,
                            handler: route.handler.clone(),
                        });
                        self.superseded_routes.push(false);
                        if let Some(caller) = mount.caller {
                            self.fn_route_indices
                                .entry(caller)
                                .or_default()
                                .push(new_idx);
                        }
                    }
                }
            }
        }
        if self.superseded_routes.iter().any(|&s| s) {
            let mut kept = Vec::with_capacity(self.syntax.routes.len());
            for (idx, route) in self.syntax.routes.drain(..).enumerate() {
                if !self.superseded_routes.get(idx).copied().unwrap_or(false) {
                    kept.push(route);
                }
            }
            self.syntax.routes = kept;
        }
        let mut deduped = Vec::with_capacity(self.syntax.routes.len());
        for route in self.syntax.routes.drain(..) {
            if !deduped.contains(&route) {
                deduped.push(route);
            }
        }
        self.syntax.routes = deduped;
    }

    fn lookup_thread_local_expr(&self, expr: &Expr) -> Option<TypeRef> {
        let Expr::Path(path) = unwrap_parens(expr) else {
            return None;
        };
        if path.qself.is_some() {
            return None;
        }
        let parts = self.expand_self_path(&path.path)?;
        if parts.len() == 1 {
            if self.local(&parts[0]).is_some() {
                return None;
            }
            if let Some((_, ty)) = self
                .block_thread_locals
                .iter()
                .rev()
                .find(|(name, _)| name == &parts[0])
            {
                return Some(ty.clone());
            }
        }
        let key = Self::resolve_module_and_name_from(&self.module, &parts)?;
        if key.0 != self.module {
            return None;
        }
        self.local_thread_locals.get(&key)?.clone()
    }

    fn visit_json_node(&mut self, node: &JsonNode) {
        match node {
            JsonNode::Null => {}
            JsonNode::Expr(expr) => self.visit_expr(expr),
            JsonNode::Array(items) => {
                for item in items {
                    self.visit_json_node(item);
                }
            }
            JsonNode::Object(entries) => {
                for (key, val) in entries {
                    if let Some(key_expr) = key {
                        self.visit_expr(key_expr);
                    }
                    self.visit_json_node(val);
                }
            }
        }
    }

    fn visit_thread_local_entries(&mut self, entries: &[ThreadLocalEntry]) {
        for entry in entries {
            let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
            let prev_str_floor =
                std::mem::replace(&mut self.local_str_lits_floor, self.local_str_lits.len());
            let prev_generics = self.push_generics_floor();
            self.with_symbol(&entry.ident, "static", entry.span, false, |this| {
                for attr in &entry.attrs {
                    this.visit_attribute(attr);
                }
                this.visit_type(&entry.ty);
                this.visit_expr(&entry.init);
            });
            self.pop_generics_floor(prev_generics);
            self.local_str_lits_floor = prev_str_floor;
            self.locals_floor = prev_floor;
            if !self.scope_starts.is_empty()
                && let Some(ty) = self.extract_type_ref(&entry.ty, GenericMode::Filter, false)
            {
                self.block_thread_locals
                    .push((identifier(&entry.ident), ty));
            }
        }
    }

    fn visit_lazy_static_entries(&mut self, entries: &[LazyStaticEntry]) {
        for entry in entries {
            let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
            let prev_str_floor =
                std::mem::replace(&mut self.local_str_lits_floor, self.local_str_lits.len());
            let prev_generics = self.push_generics_floor();
            self.with_symbol(&entry.ident, "static", entry.span, false, |this| {
                let symbol = this.symbol.unwrap();
                this.record_symbol_type(symbol, &entry.ty, false);
                for attr in &entry.attrs {
                    this.visit_attribute(attr);
                }
                this.visit_type(&entry.ty);
                this.visit_expr(&entry.init);
            });
            self.pop_generics_floor(prev_generics);
            self.local_str_lits_floor = prev_str_floor;
            self.locals_floor = prev_floor;
        }
    }

    fn visit_proptest_fns(&mut self, entries: &[ProptestFnEntry]) {
        for entry in entries {
            let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
            let prev_str_floor =
                std::mem::replace(&mut self.local_str_lits_floor, self.local_str_lits.len());
            let prev_generics = self.push_generics_floor();
            let test = is_test(&entry.attrs);
            self.with_symbol(&entry.ident, "function", entry.span, test, |this| {
                let symbol = this.symbol.unwrap();
                this.with_generics(&entry.generics, |this| {
                    if let syn::ReturnType::Type(_, ty) = &entry.output {
                        this.record_symbol_type(symbol, ty, entry.is_async);
                        this.visit_type(ty);
                    }
                    for attr in &entry.attrs {
                        this.visit_attribute(attr);
                    }
                    for param in &entry.params {
                        match param {
                            ProptestParam::Strategy { strategy, .. } => {
                                this.visit_expr(strategy);
                            }
                            ProptestParam::Typed { ty, .. } => {
                                this.visit_type(ty);
                            }
                        }
                    }
                    this.push_scope();
                    for param in &entry.params {
                        match param {
                            ProptestParam::Strategy { pat, .. } => {
                                this.visit_pat(pat);
                                this.bind(pat, None);
                            }
                            ProptestParam::Typed { pat, ty } => {
                                this.visit_pat(pat);
                                let local_ty = this.local_type_from_syn(ty);
                                this.bind(pat, local_ty);
                            }
                        }
                    }
                    this.visit_block(&entry.body);
                    this.pop_scope();
                });
            });
            self.pop_generics_floor(prev_generics);
            self.local_str_lits_floor = prev_str_floor;
            self.locals_floor = prev_floor;
        }
    }

    fn visit_proptest_closure(&mut self, entry: &ProptestClosureEntry) {
        if let Some(cfg) = &entry.config {
            self.visit_expr(cfg);
        }
        for param in &entry.params {
            match param {
                ProptestParam::Strategy { strategy, .. } => self.visit_expr(strategy),
                ProptestParam::Typed { ty, .. } => self.visit_type(ty),
            }
        }
        self.push_scope();
        for param in &entry.params {
            match param {
                ProptestParam::Strategy { pat, .. } => {
                    self.visit_pat(pat);
                    self.bind(pat, None);
                }
                ProptestParam::Typed { pat, ty } => {
                    self.visit_pat(pat);
                    let local_ty = self.local_type_from_syn(ty);
                    self.bind(pat, local_ty);
                }
            }
        }
        self.visit_block(&entry.body);
        self.pop_scope();
    }

    fn record_data_ref(&mut self, table: String, line: usize) {
        let normalized = normalize_sql_table_name(&table);
        if !is_valid_sql_table_name(&normalized) {
            return;
        }
        self.syntax.references.push(Reference {
            path: vec![normalized],
            module: self.module.clone(),
            from: self.symbol,
            kind: Kind::Data,
            line,
            inferred_receiver: false,
        });
    }

    fn lookup_local_str(&self, name: &str) -> Option<&str> {
        if let Some((_, val)) = self.local_str_lits[self.local_str_lits_floor..]
            .iter()
            .rev()
            .find(|(local, _)| local == name)
        {
            return val.as_deref();
        }
        if self.local(name).is_some() {
            return None;
        }
        self.local_const_strs
            .get(&(self.module.clone(), name.to_owned()))?
            .as_deref()
    }

    fn expr_sql_literal(&self, expr: &Expr) -> Option<(String, usize, bool)> {
        match expr {
            Expr::Lit(lit) => match &lit.lit {
                syn::Lit::Str(s) => Some((s.value(), s.span().start().line, true)),
                _ => None,
            },
            Expr::Paren(p) => self.expr_sql_literal(&p.expr),
            Expr::Group(g) => self.expr_sql_literal(&g.expr),
            Expr::Reference(r) => self.expr_sql_literal(&r.expr),
            Expr::Macro(mac) => expr_static_str(expr).map(|s| (s, mac.span().start().line, false)),
            Expr::Path(p) if p.qself.is_none() => {
                let ident = p.path.get_ident()?;
                let name = identifier(ident);
                let val = self.lookup_local_str(&name)?;
                Some((val.to_owned(), p.span().start().line, false))
            }
            _ => None,
        }
    }

    fn record_sql_from_expr(&mut self, expr: &Expr) -> bool {
        let Some((sql, base_line, use_line_offsets)) = self.expr_sql_literal(expr) else {
            return false;
        };
        let refs = extract_sql_table_refs(&sql);
        if refs.is_empty() {
            return false;
        }
        for (table, line_off) in refs {
            let line = if use_line_offsets {
                base_line + line_off
            } else {
                base_line
            };
            self.record_data_ref(table, line);
        }
        true
    }

    fn record_orm_table_attrs(&mut self, attrs: &[syn::Attribute]) {
        let mut sea_schema: Option<String> = None;
        let mut sea_table: Option<(String, usize)> = None;
        for attr in attrs {
            let Some(last) = attr.path().segments.last() else {
                continue;
            };
            let syn::Meta::List(list) = &attr.meta else {
                continue;
            };
            if last.ident == "sea_orm" {
                if let Ok(parsed) = parse_sea_orm_table_attr(list.tokens.clone()) {
                    if parsed.schema.is_some() {
                        sea_schema = parsed.schema;
                    }
                    if parsed.table.is_some() {
                        sea_table = parsed.table;
                    }
                }
            } else if last.ident == "diesel"
                && let Ok(Some((table, line))) = parse_diesel_table_attr(list.tokens.clone())
            {
                self.record_data_ref(table, line);
            }
        }
        if let Some((table, line)) = sea_table {
            let combined = match sea_schema {
                Some(schema) if !schema.is_empty() && !table.contains('.') => {
                    format!("{schema}.{table}")
                }
                _ => table,
            };
            self.record_data_ref(combined, line);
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
        let previous_str_floor =
            std::mem::replace(&mut self.local_str_lits_floor, self.local_str_lits.len());
        let previous_generics_floor = self.push_generics_floor();
        match item {
            Item::Fn(function) => self.with_symbol(
                &function.sig.ident,
                "function",
                item.span(),
                is_test(&function.attrs),
                |this| {
                    let symbol = this.symbol.unwrap();
                    if this.scope_starts.is_empty() {
                        insert_unique(
                            &mut this.local_fns,
                            (this.module.clone(), identifier(&function.sig.ident)),
                            symbol,
                        );
                    }
                    this.record_attr_routes(&function.attrs, symbol);
                    this.record_rstest_fixture_calls(function);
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
                let prev_trait_methods = std::mem::replace(
                    &mut self.trait_impl_methods,
                    implementation.trait_.is_some().then(Vec::new),
                );
                self.with_generics(&implementation.generics, |this| {
                    let previous =
                        std::mem::replace(&mut this.owner, type_path(&implementation.self_ty));
                    visit::visit_item_impl(this, implementation);
                    if let Some((_, trait_path, _)) = &implementation.trait_ {
                        let methods = this.trait_impl_methods.take().unwrap_or_default();
                        let mut target_path = this.owner.clone().unwrap_or_default();
                        // Blanket impls like `impl<T> Trait for T` have no concrete target type.
                        if target_path.len() == 1 && this.is_generic(&target_path[0]) {
                            target_path.clear();
                        }
                        this.syntax.trait_impls.push(TraitImpl {
                            module: this.module.clone(),
                            from: this.symbol,
                            trait_path: path_parts(trait_path),
                            target_path,
                            methods,
                        });
                    }
                    this.owner = previous;
                });
                self.trait_impl_methods = prev_trait_methods;
            }
            Item::Struct(value) => {
                self.with_symbol(&value.ident, "struct", item.span(), false, |this| {
                    let owner = this.symbol.unwrap();
                    let name = this.syntax.symbols[owner].name.clone();
                    this.record_orm_table_attrs(&value.attrs);
                    this.with_generics(&value.generics, |this| {
                        let prev_owner = this.owner.replace(vec![name]);
                        this.record_struct_fields(owner, &value.fields);
                        this.owner = prev_owner;
                        visit::visit_item_struct(this, value);
                    });
                })
            }
            Item::Enum(value) => {
                self.with_symbol(&value.ident, "enum", item.span(), false, |this| {
                    let owner = this.symbol.unwrap();
                    let name = this.syntax.symbols[owner].name.clone();
                    this.record_orm_table_attrs(&value.attrs);
                    this.with_generics(&value.generics, |this| {
                        let prev_owner = this.owner.replace(vec![name]);
                        this.record_enum_fields(owner, &value.variants);
                        this.owner = prev_owner;
                        visit::visit_item_enum(this, value);
                    });
                })
            }
            Item::Union(value) => {
                self.with_symbol(&value.ident, "union", item.span(), false, |this| {
                    let owner = this.symbol.unwrap();
                    this.with_generics(&value.generics, |this| {
                        for field in &value.fields.named {
                            if let Some(ident) = &field.ident
                                && let Some(ty) = this.extract_type_ref(
                                    &field.ty,
                                    GenericMode::FieldBounds,
                                    false,
                                )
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
                    let trait_symbol = this.symbol.unwrap();
                    for supertrait_path in this.extract_trait_bounds(&value.supertraits) {
                        this.syntax.trait_supertraits.push(TraitSupertrait {
                            trait_symbol,
                            supertrait_path,
                        });
                    }
                    this.with_generics(&value.generics, |this| {
                        let trait_name = this.syntax.symbols[trait_symbol].name.clone();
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
                } else if value
                    .mac
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| s.ident == "cfg_if")
                    && let Ok(branches) = value.mac.parse_body_with(parse_cfg_if_items)
                {
                    for branch in &branches {
                        for inner in branch {
                            self.visit_item(inner);
                        }
                    }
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
        self.pop_generics_floor(previous_generics_floor);
        self.local_str_lits_floor = previous_str_floor;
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
                if let Some(methods) = &mut this.trait_impl_methods {
                    methods.push(symbol);
                }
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

    fn visit_impl_item_macro(&mut self, node: &'ast syn::ImplItemMacro) {
        if node
            .mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "cfg_if")
            && let Ok(branches) = node.mac.parse_body_with(parse_cfg_if_impl_items)
        {
            for branch in &branches {
                for inner in branch {
                    self.visit_impl_item(inner);
                }
            }
            return;
        }
        visit::visit_impl_item_macro(self, node);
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
        let saved_structs = self.block_structs.len();
        let saved_enums = self.block_enums.len();
        let saved_thread_locals = self.block_thread_locals.len();
        for stmt in &block.stmts {
            if let syn::Stmt::Item(item) = stmt {
                match item {
                    Item::Struct(value) => {
                        let name = identifier(&value.ident);
                        let prev_floor = self.push_generics_floor();
                        let prev_owner = self.owner.replace(vec![name.clone()]);
                        let info = self.with_generics_ret(&value.generics, |this| {
                            this.extract_local_struct_info(&value.fields)
                        });
                        self.owner = prev_owner;
                        self.pop_generics_floor(prev_floor);
                        self.block_structs.push((name, info));
                    }
                    Item::Enum(value) => {
                        let name = identifier(&value.ident);
                        let prev_floor = self.push_generics_floor();
                        let prev_owner = self.owner.replace(vec![name.clone()]);
                        let info = self.with_generics_ret(&value.generics, |this| {
                            this.extract_local_enum_info(&value.variants)
                        });
                        self.owner = prev_owner;
                        self.pop_generics_floor(prev_floor);
                        self.block_enums.push((name, info));
                    }
                    _ => {}
                }
            }
        }
        visit::visit_block(self, block);
        self.block_thread_locals.truncate(saved_thread_locals);
        self.block_enums.truncate(saved_enums);
        self.block_structs.truncate(saved_structs);
        self.pop_scope();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        let route_start = self.syntax.routes.len();
        visit::visit_local(self, local);
        if matches!(local.pat, Pat::Wild(_)) {
            return;
        }
        if let Some(init) = &local.init
            && let Some(var_name) = pat_single_ident(&local.pat)
            && !self.scope_starts.is_empty()
        {
            let static_str = (init.diverge.is_none() && pat_is_immutable_ident(&local.pat))
                .then(|| expr_static_str(&init.expr))
                .flatten();
            self.local_str_lits.push((var_name.clone(), static_str));
            if let Some(base) = self.receiver_route_base(&init.expr) {
                self.route_scope_locals.push((var_name.clone(), base));
            }
            if self.route_prefixes.is_empty() && self.syntax.routes.len() > route_start {
                let indices: Vec<usize> = (route_start..self.syntax.routes.len())
                    .filter(|&i| !self.superseded_routes.get(i).copied().unwrap_or(false))
                    .collect();
                if !indices.is_empty() {
                    let routes = indices
                        .iter()
                        .map(|&i| self.syntax.routes[i].clone())
                        .collect();
                    self.router_locals.push((var_name, routes, indices));
                }
            }
        } else if let Some(var_name) = pat_single_ident(&local.pat)
            && !self.scope_starts.is_empty()
        {
            self.local_str_lits.push((var_name, None));
        }
        let inferred = local
            .init
            .as_ref()
            .and_then(|init| self.expr_type(&init.expr));
        if local
            .init
            .as_ref()
            .is_some_and(|init| init.diverge.is_some())
        {
            self.bind_refutable_with(&local.pat, inferred);
        } else {
            self.bind(&local.pat, inferred);
        }
    }

    // Closure parameters, `for` patterns, `match` arms and `if let`/`while let`
    // bind locals for their body only, so a binding named like an item there is
    // no reference to the item, and a use after the body still is.
    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        self.visit_expr_closure_with(closure, &[]);
    }

    fn visit_expr_for_loop(&mut self, looped: &'ast syn::ExprForLoop) {
        self.visit_expr(&looped.expr);
        let elem_ty = self
            .expr_type(&looped.expr)
            .and_then(|ty| ty.with_step(ReceiverStep::IterElem));
        self.push_scope();
        self.visit_pat(&looped.pat);
        self.bind(&looped.pat, elem_ty);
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
        for attr in &branch.attrs {
            self.visit_attribute(attr);
        }
        self.push_scope();
        self.visit_expr(&branch.cond);
        self.visit_block(&branch.then_branch);
        self.pop_scope();
        if let Some((_, other)) = &branch.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, looped: &'ast syn::ExprWhile) {
        for attr in &looped.attrs {
            self.visit_attribute(attr);
        }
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
            if !call.args.is_empty() && is_sql_query_call_path(&path.path) {
                self.record_sql_from_expr(&call.args[0]);
            }
        } else {
            self.visit_expr(&call.func);
        }
        for arg in &call.args {
            self.visit_expr(arg);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = identifier(&call.method);
        let recv_ty = self.expr_type(&call.receiver);
        match recv_ty.clone() {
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
            Some(LocalType::Tuple(_) | LocalType::FallibleTuple(_) | LocalType::Async { .. })
            | None => {
                self.reference(vec![method.clone()], Kind::Method, call.method.span(), true);
            }
        }
        // `rusqlite`, `tokio_postgres`, `postgres`, and `sqlx::Executor` SQL queries.
        if !call.args.is_empty() && is_sql_query_method(&method) {
            self.record_sql_from_expr(&call.args[0]);
        }
        // `thread_local!` `LocalKey::{with, try_with, with_borrow, with_borrow_mut}` closure binding.
        if matches!(
            method.as_str(),
            "with" | "try_with" | "with_borrow" | "with_borrow_mut"
        ) && call.args.len() == 1
            && let Some(closure) = expr_closure(&call.args[0])
            && closure.inputs.len() == 1
            && let Some(mut tl_ty) = self.lookup_thread_local_expr(&call.receiver)
        {
            let param_ty = if matches!(method.as_str(), "with_borrow" | "with_borrow_mut") {
                if tl_ty.wrappers.first() == Some(&Wrapper::RefCell) {
                    tl_ty.wrappers.remove(0);
                    LocalType::from_type_ref(tl_ty)
                } else {
                    None
                }
            } else {
                LocalType::from_type_ref(tl_ty)
            };
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.visit_expr_closure_with(closure, &[param_ty]);
            return;
        }
        // Axum `.nest("/prefix", sub_router)` (inline, local var, or same-file helper fn).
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
            self.visit_mounted_router_arg(&call.args[1], &prefix);
            return;
        }
        // Axum `.merge(other_router)` (propagates local/helper routes through enclosing prefix).
        if method == "merge" && call.args.len() == 1 {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.visit_mounted_router_arg(&call.args[0], "");
            return;
        }
        // Actix-web `web::scope("/prefix").service(...)` / `.configure(fn)`.
        if matches!(method.as_str(), "service" | "configure")
            && call.args.len() == 1
            && let Some(ReceiverRouteBase::Scope(scope_prefix)) =
                self.receiver_route_base(&call.receiver)
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.visit_mounted_router_arg(&call.args[0], &scope_prefix);
            return;
        }
        // Rocket `.mount("/prefix", routes![h1, h2])`.
        if method == "mount"
            && call.args.len() == 2
            && let Some(prefix) = expr_str_lit(&call.args[0])
            && let Expr::Macro(mac) = unwrap_parens(&call.args[1])
            && mac
                .mac
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "routes")
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.visit_expr(&call.args[0]);
            if let Ok(paths) = mac
                .mac
                .parse_body_with(Punctuated::<syn::ExprPath, Token![,]>::parse_terminated)
            {
                let full_prefix = self.combined_route_prefix_with(Some(&prefix));
                for ep in &paths {
                    if ep.qself.is_none()
                        && let Some(target_path) = self.expand_self_path(&ep.path)
                    {
                        self.deferred_mounts.push(DeferredMount {
                            prefix: full_prefix.clone(),
                            module: self.module.clone(),
                            target_path,
                            caller: self.symbol,
                        });
                    }
                    self.visit_expr_path(ep);
                }
            }
            return;
        }
        // Axum `.route("/path", get(h))` and Actix `web::scope("/prefix").route("/path", web::get().to(h))`.
        if method == "route"
            && call.args.len() == 2
            && let Some(raw_path) = expr_str_lit(&call.args[0])
        {
            let scope_prefix = match self.receiver_route_base(&call.receiver) {
                Some(ReceiverRouteBase::Scope(p)) => Some(p),
                _ => None,
            };
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.record_routes_for_path(scope_prefix.as_deref(), &raw_path, &call.args[1]);
            for arg in &call.args {
                self.visit_expr(arg);
            }
            return;
        }
        // Actix `web::resource("/orders/{id}").route(web::get().to(get_order))`.
        if method == "route"
            && call.args.len() == 1
            && let Some(ReceiverRouteBase::Resource(raw_path)) =
                self.receiver_route_base(&call.receiver)
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            self.record_routes_for_path(None, &raw_path, &call.args[0]);
            self.visit_expr(&call.args[0]);
            return;
        }
        // Actix `web::resource("/orders/{id}").to(handler)`.
        if method == "to"
            && call.args.len() == 1
            && let Some(ReceiverRouteBase::Resource(raw_path)) =
                self.receiver_route_base(&call.receiver)
            && let Some(handler) = route_handler_path(&call.args[0])
            && let Some(expanded) = self.expand_self_parts(handler)
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            let prefix = self.combined_route_prefix();
            if let Some(normalized) = join_route_paths(&prefix, &raw_path) {
                self.push_route(RustRoute {
                    method: None,
                    path: normalized,
                    handler: RouteHandler::Path {
                        module: self.module.clone(),
                        from: self.symbol,
                        path: expanded,
                    },
                });
            }
            self.visit_expr(&call.args[0]);
            return;
        }
        if let Some(recv) = recv_ty
            && let Some((closure_arg_idx, binding)) = closure_binding_for_method(&method)
            && let Some(arg) = call.args.iter().nth(closure_arg_idx)
            && let Some(closure) = expr_closure(arg)
        {
            for attr in &call.attrs {
                self.visit_attribute(attr);
            }
            self.visit_expr(&call.receiver);
            if let Some(turbofish) = &call.turbofish {
                self.visit_angle_bracketed_generic_arguments(turbofish);
            }
            for (idx, expr) in call.args.iter().enumerate() {
                if idx == closure_arg_idx {
                    let inferred = match binding {
                        ClosureBinding::FirstItem => {
                            vec![recv.clone().with_step(ReceiverStep::ClosureItem)]
                        }
                        ClosureBinding::BothItems => {
                            let item = recv.clone().with_step(ReceiverStep::ClosureItem);
                            vec![item.clone(), item]
                        }
                        ClosureBinding::SecondItem => {
                            vec![None, recv.clone().with_step(ReceiverStep::ClosureItem)]
                        }
                        ClosureBinding::RetainItem => {
                            let item = recv.clone().with_step(ReceiverStep::ClosureItem);
                            if closure.inputs.len() == 2 {
                                let k = item
                                    .clone()
                                    .and_then(|t| t.with_step(ReceiverStep::TupleField(0)));
                                let v = item.and_then(|t| t.with_step(ReceiverStep::TupleField(1)));
                                vec![k, v]
                            } else {
                                vec![item]
                            }
                        }
                        ClosureBinding::ErrItem => {
                            vec![recv.clone().with_step(ReceiverStep::UnwrapErr)]
                        }
                    };
                    self.visit_expr_closure_with(closure, &inferred);
                } else {
                    self.visit_expr(expr);
                }
            }
            return;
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
        let name = mac
            .path
            .segments
            .last()
            .map_or("", |segment| {
                raw_ident_str(&segment.ident, &mut self.scratch)
            })
            .to_owned();
        let name = name.as_str();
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
        if matches!(name, "select" | "select_biased") {
            if let Ok(arms) = mac.parse_body_with(parse_select_macro) {
                for arm in &arms {
                    if let Some(precond) = &arm.precond {
                        self.visit_expr(precond);
                    }
                    if let (Some(pat), Some(future)) = (&arm.pat, &arm.future) {
                        self.visit_expr(future);
                        let fut_ty = self.select_future_type(future);
                        self.push_scope();
                        self.visit_pat(pat);
                        self.bind_refutable_with(pat, fut_ty);
                        self.visit_expr(&arm.body);
                        self.pop_scope();
                    } else {
                        self.visit_expr(&arm.body);
                    }
                }
            }
            return;
        }
        if name == "cfg_if" {
            if let Ok(branches) = mac.parse_body_with(parse_cfg_if_blocks) {
                for branch in &branches {
                    self.visit_block(branch);
                }
            }
            return;
        }
        if name == "thread_local" {
            if let Ok(entries) = mac.parse_body_with(parse_thread_local_entries) {
                self.visit_thread_local_entries(&entries);
            }
            return;
        }
        if name == "lazy_static" {
            if let Ok(entries) = mac.parse_body_with(parse_lazy_static_entries) {
                self.visit_lazy_static_entries(&entries);
            }
            return;
        }
        if name == "proptest" {
            if let Ok(entries) = mac.parse_body_with(parse_proptest_fns) {
                self.visit_proptest_fns(&entries);
            } else if let Ok(closure) = mac.parse_body_with(parse_proptest_closure) {
                self.visit_proptest_closure(&closure);
            } else {
                self.visit_macro_tokens_fallback(mac.tokens.clone(), 0);
            }
            return;
        }
        if name == "table"
            && let Ok(diesel_table) = mac.parse_body_with(parse_diesel_table_macro)
        {
            self.record_data_ref(diesel_table.table_name, diesel_table.line);
            return;
        }
        if matches!(name, "query_as" | "query_as_unchecked")
            && let Ok((ty, sql_expr, args)) = mac.parse_body_with(parse_sqlx_query_as_macro)
        {
            let is_sqlx = mac.path.segments.iter().any(|s| s.ident == "sqlx")
                || self.imports_from_crate("sqlx", name);
            let has_sql = self.record_sql_from_expr(&sql_expr);
            if is_sqlx || has_sql {
                self.visit_type(&ty);
                self.visit_expr(&sql_expr);
                for arg in &args {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        if matches!(
            name,
            "query" | "query_unchecked" | "query_scalar" | "query_scalar_unchecked"
        ) && let Ok((sql_expr, args)) = mac.parse_body_with(parse_sqlx_query_macro)
        {
            let is_sqlx = mac.path.segments.iter().any(|s| s.ident == "sqlx")
                || self.imports_from_crate("sqlx", name);
            let has_sql = self.record_sql_from_expr(&sql_expr);
            if is_sqlx || has_sql {
                self.visit_expr(&sql_expr);
                for arg in &args {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        if name == "params"
            && (mac.path.segments.iter().any(|s| s.ident == "rusqlite")
                || self.imports_from_crate("rusqlite", "params"))
        {
            if let Ok(expressions) =
                mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            {
                for expression in &expressions {
                    self.visit_expr(expression);
                }
            }
            return;
        }
        if name == "json" {
            if let Ok(node) = mac.parse_body_with(parse_json_macro) {
                self.visit_json_node(&node);
            }
            return;
        }
        if name == "routes" {
            if let Ok(paths) =
                mac.parse_body_with(Punctuated::<syn::ExprPath, Token![,]>::parse_terminated)
            {
                for ep in &paths {
                    self.visit_expr_path(ep);
                }
            }
            return;
        }
        let is_log_or_tracing = matches!(
            name,
            "info"
                | "warn"
                | "error"
                | "debug"
                | "trace"
                | "info_span"
                | "warn_span"
                | "error_span"
                | "debug_span"
                | "trace_span"
        ) || (matches!(name, "event" | "span")
            && (mac.path.segments.iter().any(|s| s.ident == "tracing")
                || self.imports_from_crate("tracing", name)))
            || (name == "log"
                && (mac.path.segments.iter().any(|s| s.ident == "log")
                    || self.imports_from_crate("log", "log")));
        if is_log_or_tracing {
            if let Ok(expressions) = mac.parse_body_with(parse_log_or_tracing_args) {
                for expr in &expressions {
                    self.visit_expr(expr);
                }
            }
            return;
        }
        let standard = matches!(
            name,
            "assert"
                | "assert_eq"
                | "assert_ne"
                | "debug_assert"
                | "debug_assert_eq"
                | "debug_assert_ne"
                | "prop_assert"
                | "prop_assert_eq"
                | "prop_assert_ne"
                | "prop_assume"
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
                | "ensure"
                | "bail"
                | "anyhow"
                | "join"
                | "try_join"
        );
        // `stringify!` turns its tokens into text, and a `macro_rules!` body is patterns.
        let other = self.every_macro && !matches!(name, "stringify" | "macro_rules");
        if standard || other {
            if let Ok(expressions) =
                mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            {
                let named_arg_start = format_named_arg_start(name);
                for (idx, expression) in expressions.iter().enumerate() {
                    match expression {
                        // A named format argument (`format!("{x}", x = compute())`) or structured
                        // field (`macro!(value = 3)`) names no item on its left-hand side.
                        Expr::Assign(field)
                            if (!standard
                                || (named_arg_start.is_some_and(|start| idx >= start)
                                    && is_bare_ident_expr(&field.left))) =>
                        {
                            self.visit_expr(&field.right);
                        }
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

fn member_name(member: &syn::Member) -> String {
    match member {
        syn::Member::Named(ident) => identifier(ident),
        syn::Member::Unnamed(index) => index.index.to_string(),
    }
}

fn insert_unique<K: Eq + std::hash::Hash, V: Eq>(
    map: &mut HashMap<K, Option<V>>,
    key: K,
    value: V,
) {
    match map.entry(key) {
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(Some(value));
        }
        std::collections::hash_map::Entry::Occupied(mut slot) => {
            if slot.get().as_ref() != Some(&value) {
                slot.insert(None);
            }
        }
    }
}

fn relative_module_path(from_mod: &[String], to_mod: &[String], name: &str) -> Vec<String> {
    let common = from_mod
        .iter()
        .zip(to_mod.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let supers = from_mod.len() - common;
    let mut path = Vec::with_capacity(supers + (to_mod.len() - common) + 1);
    for _ in 0..supers {
        path.push("super".to_owned());
    }
    path.extend(to_mod[common..].iter().cloned());
    path.push(name.to_owned());
    path
}

fn type_path(ty: &Type) -> Option<Vec<String>> {
    match ty {
        Type::Path(path) if path.qself.is_none() => Some(path_parts(&path.path)),
        Type::Reference(reference) => type_path(&reference.elem),
        Type::Paren(paren) => type_path(&paren.elem),
        _ => None,
    }
}

fn extract_future_output(bounds: &Punctuated<syn::TypeParamBound, Token![+]>) -> Option<&Type> {
    for bound in bounds {
        let syn::TypeParamBound::Trait(tb) = bound else {
            continue;
        };
        if !matches!(tb.modifier, syn::TraitBoundModifier::None) {
            continue;
        }
        let Some(last) = tb.path.segments.last() else {
            continue;
        };
        if last.ident != "Future" && last.ident != "IntoFuture" {
            continue;
        }
        let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
            continue;
        };
        for arg in &args.args {
            if let syn::GenericArgument::AssocType(assoc) = arg
                && assoc.ident == "Output"
            {
                return Some(&assoc.ty);
            }
        }
    }
    None
}

fn parse_cfg_if_with<T>(
    input: syn::parse::ParseStream<'_>,
    mut parse_branch: impl FnMut(syn::parse::ParseStream<'_>) -> syn::Result<T>,
) -> syn::Result<Vec<T>> {
    let mut branches = Vec::new();
    let _: Token![if] = input.parse()?;
    let attrs = syn::Attribute::parse_outer(input)?;
    if attrs.is_empty() {
        return Err(input.error("expected #[cfg(...)] attribute in cfg_if!"));
    }
    let content;
    syn::braced!(content in input);
    branches.push(parse_branch(&content)?);
    while input.peek(Token![else]) {
        let _: Token![else] = input.parse()?;
        if input.peek(Token![if]) {
            let _: Token![if] = input.parse()?;
            let attrs = syn::Attribute::parse_outer(input)?;
            if attrs.is_empty() {
                return Err(input.error("expected #[cfg(...)] attribute in cfg_if!"));
            }
            let content;
            syn::braced!(content in input);
            branches.push(parse_branch(&content)?);
        } else {
            let content;
            syn::braced!(content in input);
            branches.push(parse_branch(&content)?);
            break;
        }
    }
    if !input.is_empty() {
        return Err(input.error("unexpected trailing tokens in cfg_if!"));
    }
    Ok(branches)
}

fn parse_cfg_if_items(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<Vec<Item>>> {
    parse_cfg_if_with(input, |content| {
        let mut items = Vec::new();
        while !content.is_empty() {
            items.push(content.parse::<Item>()?);
        }
        Ok(items)
    })
}

fn parse_cfg_if_impl_items(
    input: syn::parse::ParseStream<'_>,
) -> syn::Result<Vec<Vec<syn::ImplItem>>> {
    parse_cfg_if_with(input, |content| {
        let mut items = Vec::new();
        while !content.is_empty() {
            items.push(content.parse::<syn::ImplItem>()?);
        }
        Ok(items)
    })
}

fn parse_cfg_if_blocks(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<syn::Block>> {
    parse_cfg_if_with(input, |content| {
        let stmts = syn::Block::parse_within(content)?;
        Ok(syn::Block {
            brace_token: syn::token::Brace::default(),
            stmts,
        })
    })
}

struct ThreadLocalEntry {
    attrs: Vec<syn::Attribute>,
    ident: syn::Ident,
    ty: Type,
    init: Expr,
    span: Span,
}

fn parse_thread_local_entries(
    input: syn::parse::ParseStream<'_>,
) -> syn::Result<Vec<ThreadLocalEntry>> {
    let mut entries = Vec::new();
    while !input.is_empty() {
        let attrs = syn::Attribute::parse_outer(input)?;
        let vis: syn::Visibility = input.parse()?;
        let static_kw: Token![static] = input.parse()?;
        let ident: syn::Ident = input.parse()?;
        let _: Token![:] = input.parse()?;
        let ty: Type = input.parse()?;
        let _: Token![=] = input.parse()?;
        let init: Expr = input.parse()?;
        let semi: Option<Token![;]> = input.parse()?;
        if semi.is_none() && !input.is_empty() {
            return Err(input.error("expected `;` between thread_local! items"));
        }
        let start_span = attrs
            .first()
            .map(Spanned::span)
            .or_else(|| (!matches!(vis, syn::Visibility::Inherited)).then(|| vis.span()))
            .unwrap_or(static_kw.span);
        let end_span = semi.map(|s| s.span).unwrap_or_else(|| init.span());
        let span = start_span.join(end_span).unwrap_or_else(|| ident.span());
        entries.push(ThreadLocalEntry {
            attrs,
            ident,
            ty,
            init,
            span,
        });
    }
    Ok(entries)
}

struct LazyStaticEntry {
    attrs: Vec<syn::Attribute>,
    ident: syn::Ident,
    ty: Type,
    init: Expr,
    span: Span,
}

fn parse_lazy_static_entries(
    input: syn::parse::ParseStream<'_>,
) -> syn::Result<Vec<LazyStaticEntry>> {
    let mut entries = Vec::new();
    while !input.is_empty() {
        let attrs = syn::Attribute::parse_outer(input)?;
        let vis: syn::Visibility = input.parse()?;
        let static_kw: Token![static] = input.parse()?;
        let _: Token![ref] = input.parse()?;
        let ident: syn::Ident = input.parse()?;
        let _: Token![:] = input.parse()?;
        let ty: Type = input.parse()?;
        let _: Token![=] = input.parse()?;
        let init: Expr = input.parse()?;
        let semi: Token![;] = input.parse()?;
        let start_span = attrs
            .first()
            .map(Spanned::span)
            .or_else(|| (!matches!(vis, syn::Visibility::Inherited)).then(|| vis.span()))
            .unwrap_or(static_kw.span);
        let span = start_span.join(semi.span).unwrap_or_else(|| ident.span());
        entries.push(LazyStaticEntry {
            attrs,
            ident,
            ty,
            init,
            span,
        });
    }
    Ok(entries)
}

struct SelectArm {
    pat: Option<Pat>,
    future: Option<Expr>,
    precond: Option<Expr>,
    body: Expr,
}

fn parse_arm_body(input: syn::parse::ParseStream<'_>) -> syn::Result<Expr> {
    if input.peek(syn::token::Brace) {
        let fork = input.fork();
        if let Ok(block) = fork.parse::<syn::Block>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::Block(syn::ExprBlock {
                attrs: Vec::new(),
                label: None,
                block,
            }));
        }
    } else if input.peek(Token![if]) {
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::ExprIf>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::If(expr));
        }
    } else if input.peek(Token![match]) {
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::ExprMatch>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::Match(expr));
        }
    } else if input.peek(Token![loop]) {
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::ExprLoop>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::Loop(expr));
        }
    } else if input.peek(Token![while]) {
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::ExprWhile>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::While(expr));
        }
    } else if input.peek(Token![for]) {
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::ExprForLoop>()
            && !fork.peek(Token![.])
            && !fork.peek(Token![?])
        {
            input.advance_to(&fork);
            return Ok(Expr::ForLoop(expr));
        }
    }
    input.parse()
}

fn parse_select_macro(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<SelectArm>> {
    if input.peek(syn::Ident) && input.peek2(Token![;]) {
        let fork = input.fork();
        let ident: syn::Ident = fork.parse()?;
        if ident == "biased" {
            let _: Token![;] = fork.parse()?;
            input.advance_to(&fork);
        }
    }
    let mut arms = Vec::new();
    while !input.is_empty() {
        let _ = syn::Attribute::parse_outer(input)?;
        if input.peek(Token![else]) && input.peek2(Token![=>]) {
            let _: Token![else] = input.parse()?;
            let _: Token![=>] = input.parse()?;
            let body = parse_arm_body(input)?;
            let _ = input.parse::<Option<Token![,]>>()?;
            arms.push(SelectArm {
                pat: None,
                future: None,
                precond: None,
                body,
            });
            continue;
        }
        if input.peek(syn::Ident) && input.peek2(Token![=>]) {
            let fork = input.fork();
            let ident: syn::Ident = fork.parse()?;
            if ident == "default" || ident == "complete" {
                let _: Token![=>] = fork.parse()?;
                input.advance_to(&fork);
                let body = parse_arm_body(input)?;
                let _ = input.parse::<Option<Token![,]>>()?;
                arms.push(SelectArm {
                    pat: None,
                    future: None,
                    precond: None,
                    body,
                });
                continue;
            }
        }
        let pat = Pat::parse_multi_with_leading_vert(input)?;
        let _: Token![=] = input.parse()?;
        let future: Expr = input.parse()?;
        let precond = if input.peek(Token![,]) && input.peek2(Token![if]) {
            let _: Token![,] = input.parse()?;
            let _: Token![if] = input.parse()?;
            Some(input.parse::<Expr>()?)
        } else if input.peek(Token![if]) {
            let _: Token![if] = input.parse()?;
            Some(input.parse::<Expr>()?)
        } else {
            None
        };
        let _: Token![=>] = input.parse()?;
        let body = parse_arm_body(input)?;
        let _ = input.parse::<Option<Token![,]>>()?;
        arms.push(SelectArm {
            pat: Some(pat),
            future: Some(future),
            precond,
            body,
        });
    }
    Ok(arms)
}

enum JsonNode {
    Null,
    Expr(Box<Expr>),
    Array(Vec<JsonNode>),
    Object(Vec<(Option<Box<Expr>>, JsonNode)>),
}

fn parse_json_macro(input: syn::parse::ParseStream<'_>) -> syn::Result<JsonNode> {
    let node = parse_json_node(input, 0)?;
    if !input.is_empty() {
        return Err(input.error("unexpected trailing tokens in json!"));
    }
    Ok(node)
}

fn parse_json_node(input: syn::parse::ParseStream<'_>, depth: u8) -> syn::Result<JsonNode> {
    if depth > 64 {
        return Err(input.error("json! nesting too deep"));
    }
    if input.peek(syn::Ident) {
        let fork = input.fork();
        let ident: syn::Ident = fork.parse()?;
        if ident == "null" && (fork.is_empty() || fork.peek(Token![,])) {
            let _: syn::Ident = input.parse()?;
            return Ok(JsonNode::Null);
        }
    }
    if input.peek(syn::token::Brace) {
        let fork = input.fork();
        let content;
        syn::braced!(content in fork);
        let parsed = (|| -> syn::Result<Vec<(Option<Box<Expr>>, JsonNode)>> {
            let mut entries = Vec::new();
            while !content.is_empty() {
                let key = if content.peek(syn::LitStr) {
                    let _: syn::LitStr = content.parse()?;
                    None
                } else {
                    Some(Box::new(content.parse::<Expr>()?))
                };
                let _: Token![:] = content.parse()?;
                let val = parse_json_node(&content, depth + 1)?;
                entries.push((key, val));
                if !content.is_empty() {
                    let _: Token![,] = content.parse()?;
                }
            }
            Ok(entries)
        })();
        if let Ok(entries) = parsed
            && (fork.is_empty() || fork.peek(Token![,]))
        {
            input.advance_to(&fork);
            return Ok(JsonNode::Object(entries));
        }
    }
    if input.peek(syn::token::Bracket) {
        let fork = input.fork();
        let content;
        syn::bracketed!(content in fork);
        let parsed = (|| -> syn::Result<Vec<JsonNode>> {
            let mut items = Vec::new();
            while !content.is_empty() {
                items.push(parse_json_node(&content, depth + 1)?);
                if !content.is_empty() {
                    let _: Token![,] = content.parse()?;
                }
            }
            Ok(items)
        })();
        if let Ok(items) = parsed
            && (fork.is_empty() || fork.peek(Token![,]))
        {
            input.advance_to(&fork);
            return Ok(JsonNode::Array(items));
        }
    }
    Ok(JsonNode::Expr(Box::new(input.parse()?)))
}

fn is_log_kv_modifier(ident: &syn::Ident) -> bool {
    matches!(
        ident.to_string().as_str(),
        "debug"
            | "display"
            | "serde"
            | "sval"
            | "err"
            | "as_debug"
            | "as_display"
            | "as_serde"
            | "as_sval"
            | "as_error"
    )
}

fn parse_log_or_tracing_args(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<Expr>> {
    let mut exprs = Vec::new();
    while !input.is_empty() {
        let mut parsed = false;
        // 1. `log` kv modifiers (`key:% = expr`, `key:serde = expr`, `key:%`)
        //    and `tracing`/`log` metadata prefixes (`target: expr`, `parent: expr`, `name: expr`).
        if input.peek(syn::Ident) || input.peek(syn::LitStr) {
            let fork = input.fork();
            let key_ident = if fork.peek(syn::LitStr) {
                let _: syn::LitStr = fork.parse()?;
                None
            } else {
                Some(fork.parse::<syn::Ident>()?)
            };
            if fork.peek(Token![:]) && !fork.peek(Token![::]) {
                let _: Token![:] = fork.parse()?;
                let mod_fork = fork.fork();
                let is_mod = if mod_fork.peek(Token![%]) {
                    let _: Token![%] = mod_fork.parse()?;
                    true
                } else if mod_fork.peek(Token![?]) {
                    let _: Token![?] = mod_fork.parse()?;
                    true
                } else if mod_fork.peek(syn::Ident) {
                    let m: syn::Ident = mod_fork.parse()?;
                    is_log_kv_modifier(&m)
                } else {
                    false
                };
                if is_mod && mod_fork.peek(Token![=]) {
                    let _: Token![=] = mod_fork.parse()?;
                    if mod_fork.peek(Token![%]) {
                        let _: Token![%] = mod_fork.parse()?;
                    } else if mod_fork.peek(Token![?]) {
                        let _: Token![?] = mod_fork.parse()?;
                    }
                    if let Ok(val) = mod_fork.parse::<Expr>()
                        && (mod_fork.is_empty()
                            || mod_fork.peek(Token![,])
                            || mod_fork.peek(Token![;]))
                    {
                        input.advance_to(&mod_fork);
                        exprs.push(val);
                        parsed = true;
                    }
                } else if is_mod
                    && (mod_fork.is_empty() || mod_fork.peek(Token![,]) || mod_fork.peek(Token![;]))
                {
                    input.advance_to(&mod_fork);
                    if let Some(ident) = key_ident {
                        exprs.push(Expr::Path(syn::ExprPath {
                            attrs: Vec::new(),
                            qself: None,
                            path: syn::Path::from(ident),
                        }));
                    }
                    parsed = true;
                } else if let Some(ident) = key_ident
                    && matches!(
                        ident.to_string().as_str(),
                        "target" | "parent" | "name" | "level"
                    )
                    && let Ok(val) = fork.parse::<Expr>()
                    && (fork.is_empty() || fork.peek(Token![,]) || fork.peek(Token![;]))
                {
                    input.advance_to(&fork);
                    exprs.push(val);
                    parsed = true;
                }
            }
        }
        // 2. Structured field assignments (`order_id = %order.id()`, `http.status = s.code()`,
        //    `"http.method" = %req.method()`, `count = count_items(&list)`, named format args).
        if !parsed {
            let fork = input.fork();
            let key_ok = if fork.peek(syn::LitStr) {
                fork.parse::<syn::LitStr>().is_ok()
            } else if fork.call(syn::Ident::parse_any).is_ok() {
                let mut ok = true;
                while fork.peek(Token![.]) {
                    let _: Token![.] = fork.parse()?;
                    if fork.call(syn::Ident::parse_any).is_err() {
                        ok = false;
                        break;
                    }
                }
                ok
            } else {
                false
            };
            if key_ok && fork.peek(Token![=]) {
                let _: Token![=] = fork.parse()?;
                if fork.peek(Token![%]) {
                    let _: Token![%] = fork.parse()?;
                } else if fork.peek(Token![?]) {
                    let _: Token![?] = fork.parse()?;
                }
                if let Ok(val) = fork.parse::<Expr>()
                    && (fork.is_empty() || fork.peek(Token![,]) || fork.peek(Token![;]))
                {
                    input.advance_to(&fork);
                    exprs.push(val);
                    parsed = true;
                }
            }
        }
        // 3. Shorthand sigil fields (`%order.id`, `?err`).
        if !parsed && (input.peek(Token![%]) || input.peek(Token![?])) {
            if input.peek(Token![%]) {
                let _: Token![%] = input.parse()?;
            } else {
                let _: Token![?] = input.parse()?;
            }
            exprs.push(input.parse::<Expr>()?);
            parsed = true;
        }
        // 4. Plain expression (format string, level, positional argument, shorthand local/field).
        if !parsed {
            exprs.push(input.parse::<Expr>()?);
        }
        if !input.is_empty() {
            if input.peek(Token![,]) {
                let _: Token![,] = input.parse()?;
            } else if input.peek(Token![;]) {
                let _: Token![;] = input.parse()?;
            } else {
                return Err(input.error("expected `,` or `;` in log/tracing macro"));
            }
        }
    }
    Ok(exprs)
}

fn format_named_arg_start(name: &str) -> Option<usize> {
    match name {
        "format" | "format_args" | "print" | "println" | "eprint" | "eprintln" | "panic"
        | "unreachable" | "todo" | "unimplemented" | "bail" | "anyhow" => Some(1),
        "write" | "writeln" | "ensure" | "assert" | "debug_assert" | "prop_assert"
        | "prop_assume" => Some(2),
        "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" | "prop_assert_eq"
        | "prop_assert_ne" => Some(3),
        _ => None,
    }
}

fn is_bare_ident_expr(expr: &Expr) -> bool {
    matches!(unwrap_parens(expr), Expr::Path(p) if p.qself.is_none() && p.path.get_ident().is_some())
}

fn pat_single_ident(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(binding) => Some(identifier(&binding.ident)),
        Pat::Type(annotated) => pat_single_ident(&annotated.pat),
        Pat::Paren(paren) => pat_single_ident(&paren.pat),
        Pat::Reference(reference) => pat_single_ident(&reference.pat),
        _ => None,
    }
}

fn pat_is_immutable_ident(pat: &Pat) -> bool {
    match pat {
        Pat::Ident(binding) => binding.mutability.is_none(),
        Pat::Type(annotated) => pat_is_immutable_ident(&annotated.pat),
        Pat::Paren(paren) => pat_is_immutable_ident(&paren.pat),
        Pat::Reference(reference) => pat_is_immutable_ident(&reference.pat),
        _ => false,
    }
}

fn unwrap_router_modifiers(mut expr: &Expr) -> &Expr {
    for _ in 0..16 {
        match unwrap_parens(expr) {
            Expr::MethodCall(call)
                if matches!(
                    call.method.to_string().as_str(),
                    "with_state"
                        | "layer"
                        | "route_layer"
                        | "fallback"
                        | "fallback_service"
                        | "clone"
                        | "into"
                        | "wrap"
                        | "wrap_fn"
                        | "app_data"
                        | "data"
                        | "default_service"
                        | "guard"
                ) =>
            {
                expr = &call.receiver;
            }
            other => return other,
        }
    }
    expr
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

fn is_err_path(path: &syn::Path) -> bool {
    let mut parts = path.segments.iter().map(|s| s.ident.to_string());
    match path.segments.len() {
        1 => matches!(parts.next().as_deref(), Some("Err")),
        2 => matches!(
            (parts.next().as_deref(), parts.next().as_deref()),
            (Some("Result"), Some("Err"))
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
                Some("result"),
                Some("Result"),
                Some("Err")
            )
        ),
        _ => false,
    }
}

fn is_map_type_ident(ident: &syn::Ident) -> bool {
    ident == "HashMap" || ident == "BTreeMap" || ident == "IndexMap"
}

fn classify_wrapper(path: &syn::Path) -> Option<Wrapper> {
    let last = path.segments.last()?.ident.to_string();
    let has_seg = |needle: &str| path.segments.iter().any(|s| s.ident == needle);
    match last.as_str() {
        "Option" | "Result" | "LockResult" | "TryLockResult" => Some(Wrapper::Fallible),
        "Box" => Some(Wrapper::Box),
        "Arc" => Some(Wrapper::Arc),
        "Rc" => Some(Wrapper::Rc),
        "Pin" => Some(Wrapper::Pin),
        "Cow" => Some(Wrapper::Cow),
        "ManuallyDrop" => Some(Wrapper::ManuallyDrop),
        "MutexGuard"
        | "RwLockReadGuard"
        | "RwLockWriteGuard"
        | "OwnedMutexGuard"
        | "OwnedRwLockReadGuard"
        | "OwnedRwLockWriteGuard"
        | "MappedMutexGuard"
        | "MappedRwLockReadGuard"
        | "MappedRwLockWriteGuard"
        | "Ref"
        | "RefMut"
        | "LazyCell"
        | "LazyLock" => Some(Wrapper::Guard),
        "Mutex" => Some(if has_seg("parking_lot") {
            Wrapper::DirectMutex
        } else if has_seg("tokio") {
            Wrapper::AsyncMutex
        } else {
            Wrapper::Mutex
        }),
        "RwLock" => Some(if has_seg("parking_lot") {
            Wrapper::DirectRwLock
        } else if has_seg("tokio") {
            Wrapper::AsyncRwLock
        } else {
            Wrapper::RwLock
        }),
        "RefCell" => Some(Wrapper::RefCell),
        "Cell" | "UnsafeCell" | "NonNull" => Some(Wrapper::Cell),
        "OnceCell" | "OnceLock" => Some(Wrapper::OnceCell),
        "PoisonError" | "TryLockError" => Some(Wrapper::PoisonError),
        "Vec" | "VecDeque" | "LinkedList" | "BinaryHeap" => Some(Wrapper::Collection),
        "HashSet" | "BTreeSet" | "IndexSet" => Some(Wrapper::Set),
        _ => None,
    }
}

enum TransparentCtor {
    Wrap(Wrapper),
    Wrap2(Wrapper, Wrapper),
    Identity,
    DerefUnwrap,
    LazyInit,
}

fn classify_transparent_ctor(path: &syn::Path, arg_count: usize) -> Option<TransparentCtor> {
    if arg_count != 1 {
        return None;
    }
    if is_some_or_ok_path(path) {
        return Some(TransparentCtor::Wrap(Wrapper::Fallible));
    }
    let len = path.segments.len();
    if len < 2 {
        return None;
    }
    let ty = path.segments[len - 2].ident.to_string();
    let method = path.segments[len - 1].ident.to_string();
    let has_seg = |needle: &str| path.segments.iter().any(|s| s.ident == needle);
    match (ty.as_str(), method.as_str()) {
        ("Mutex", "new" | "from") => Some(TransparentCtor::Wrap(if has_seg("parking_lot") {
            Wrapper::DirectMutex
        } else if has_seg("tokio") {
            Wrapper::AsyncMutex
        } else {
            Wrapper::Mutex
        })),
        ("RwLock", "new" | "from") => Some(TransparentCtor::Wrap(if has_seg("parking_lot") {
            Wrapper::DirectRwLock
        } else if has_seg("tokio") {
            Wrapper::AsyncRwLock
        } else {
            Wrapper::RwLock
        })),
        ("RefCell", "new" | "from") => Some(TransparentCtor::Wrap(Wrapper::RefCell)),
        ("Cell" | "UnsafeCell", "new" | "from") => Some(TransparentCtor::Wrap(Wrapper::Cell)),
        ("NonNull", "from" | "new_unchecked") => Some(TransparentCtor::Wrap(Wrapper::Cell)),
        ("NonNull", "new") => Some(TransparentCtor::Wrap2(Wrapper::Fallible, Wrapper::Cell)),
        ("OnceCell" | "OnceLock", "from") => Some(TransparentCtor::Wrap(Wrapper::OnceCell)),
        ("LazyCell" | "LazyLock", "new") => Some(TransparentCtor::LazyInit),
        ("Option", "from") => Some(TransparentCtor::Wrap(Wrapper::Fallible)),
        ("Box", "new" | "from") => Some(TransparentCtor::Wrap(Wrapper::Box)),
        ("Box", "pin") => Some(TransparentCtor::Wrap2(Wrapper::Pin, Wrapper::Box)),
        ("Arc", "new" | "from") => Some(TransparentCtor::Wrap(Wrapper::Arc)),
        ("Rc", "new" | "from") => Some(TransparentCtor::Wrap(Wrapper::Rc)),
        ("Pin", "new" | "new_unchecked" | "from") => Some(TransparentCtor::Wrap(Wrapper::Pin)),
        ("ManuallyDrop", "new") => Some(TransparentCtor::Wrap(Wrapper::ManuallyDrop)),
        ("Cow", "Borrowed" | "Owned" | "from") => Some(TransparentCtor::Wrap(Wrapper::Cow)),
        ("Arc" | "Rc", "clone") => Some(TransparentCtor::Identity),
        ("Box", "leak")
        | ("ManuallyDrop" | "Pin", "into_inner")
        | ("LazyLock" | "LazyCell", "force") => Some(TransparentCtor::DerefUnwrap),
        ("Vec" | "VecDeque" | "LinkedList" | "BinaryHeap" | "HashSet" | "BTreeSet", "from") => {
            Some(TransparentCtor::Identity)
        }
        _ => None,
    }
}

fn unwrap_parens(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Paren(p) => expr = &p.expr,
            Expr::Group(g) => expr = &g.expr,
            _ => return expr,
        }
    }
}

fn expr_closure(expr: &Expr) -> Option<&syn::ExprClosure> {
    match unwrap_parens(expr) {
        Expr::Closure(closure) => Some(closure),
        _ => None,
    }
}

fn type_contains_infer(ty: &Type) -> bool {
    match ty {
        Type::Infer(_) => true,
        Type::Reference(r) => type_contains_infer(&r.elem),
        Type::Paren(p) => type_contains_infer(&p.elem),
        Type::Group(g) => type_contains_infer(&g.elem),
        Type::Slice(s) => type_contains_infer(&s.elem),
        Type::Array(a) => type_contains_infer(&a.elem),
        Type::Path(p) => p.path.segments.iter().any(|seg| match &seg.arguments {
            syn::PathArguments::AngleBracketed(args) => args.args.iter().any(|arg| match arg {
                syn::GenericArgument::Type(inner) => type_contains_infer(inner),
                _ => false,
            }),
            _ => false,
        }),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum CombinatorKind {
    Iter,
    Fallible,
}

fn manifest_combinator_kind(recv: &LocalType) -> Option<CombinatorKind> {
    let LocalType::Chain { root, steps } = recv else {
        return None;
    };
    if let Some(last) = steps.last() {
        return match last {
            ReceiverStep::Method(m) => match m.as_str() {
                "iter" | "iter_mut" | "into_iter" | "values" | "values_mut" | "into_values"
                | "keys" | "into_keys" | "drain" | "filter" | "rev" | "skip" | "take"
                | "step_by" | "cloned" | "copied" | "peekable" | "fuse" | "cycle"
                | "take_while" | "skip_while" | "inspect" | "enumerate" | "windows" | "chunks"
                | "chunks_mut" | "chain" | "by_ref" => Some(CombinatorKind::Iter),
                "get" | "get_mut" | "first" | "first_mut" | "last" | "last_mut" | "pop"
                | "pop_front" | "pop_back" | "peek" | "next" | "next_back" | "nth" | "find"
                | "ok" | "err" | "ok_or" | "ok_or_else" | "as_ref" | "as_mut" | "as_deref"
                | "as_deref_mut" | "try_lock" | "try_read" | "try_write" | "try_borrow"
                | "try_borrow_mut" => Some(CombinatorKind::Fallible),
                _ => None,
            },
            ReceiverStep::Wrap(Wrapper::Iter | Wrapper::MapIter | Wrapper::EnumerateIter) => {
                Some(CombinatorKind::Iter)
            }
            ReceiverStep::Wrap(Wrapper::Fallible) => Some(CombinatorKind::Fallible),
            _ => None,
        };
    }
    if let ReceiverRoot::Type(ty) = root {
        let first_non_deref = ty.wrappers.iter().copied().find(|w| !w.is_auto_deref())?;
        return match first_non_deref {
            Wrapper::Iter | Wrapper::MapIter | Wrapper::EnumerateIter => Some(CombinatorKind::Iter),
            Wrapper::Fallible => Some(CombinatorKind::Fallible),
            _ => None,
        };
    }
    None
}

#[derive(Clone, Copy)]
enum ClosureBinding {
    FirstItem,
    BothItems,
    SecondItem,
    RetainItem,
    ErrItem,
}

fn closure_binding_for_method(method: &str) -> Option<(usize, ClosureBinding)> {
    match method {
        "map"
        | "and_then"
        | "for_each"
        | "try_for_each"
        | "filter"
        | "find"
        | "find_map"
        | "any"
        | "all"
        | "flat_map"
        | "filter_map"
        | "position"
        | "rposition"
        | "inspect"
        | "take_while"
        | "skip_while"
        | "partition"
        | "max_by_key"
        | "min_by_key"
        | "is_some_and"
        | "is_none_or"
        | "is_ok_and"
        | "sort_by_key"
        | "sort_unstable_by_key"
        | "binary_search_by_key"
        | "binary_search_by"
        | "dedup_by_key"
        | "map_while"
        | "and_modify" => Some((0, ClosureBinding::FirstItem)),
        "map_or" | "map_or_else" => Some((1, ClosureBinding::FirstItem)),
        "sort_by" | "sort_unstable_by" | "min_by" | "max_by" | "dedup_by" => {
            Some((0, ClosureBinding::BothItems))
        }
        "fold" | "try_fold" | "rfold" => Some((1, ClosureBinding::SecondItem)),
        "retain" | "retain_mut" => Some((0, ClosureBinding::RetainItem)),
        "unwrap_or_else" | "map_err" | "inspect_err" | "or_else" => {
            Some((0, ClosureBinding::ErrItem))
        }
        _ => None,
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
            let mut path: Option<String> = None;
            let mut methods = Vec::new();
            if let Some(m) = direct_method {
                methods.push(m);
            }
            while !input.is_empty() {
                if input.peek(Token![,]) {
                    let _: Token![,] = input.parse()?;
                    continue;
                }
                if input.peek(syn::LitStr) {
                    let lit: syn::LitStr = input.parse()?;
                    if path.is_none() {
                        path = Some(lit.value());
                    }
                    continue;
                }
                if input.peek(syn::Ident) {
                    let key: syn::Ident = input.parse()?;
                    if input.peek(Token![=]) {
                        let _: Token![=] = input.parse()?;
                        if key == "method"
                            && let Ok(lit) = input.parse::<syn::LitStr>()
                        {
                            if let Some(m) = HttpMethod::parse(&lit.value())
                                && !methods.contains(&m)
                            {
                                methods.push(m);
                            }
                        } else if key == "uri"
                            && let Ok(lit) = input.parse::<syn::LitStr>()
                        {
                            if path.is_none() {
                                path = Some(lit.value());
                            }
                        } else {
                            while !input.is_empty() && !input.peek(Token![,]) {
                                let _: proc_macro2::TokenTree = input.parse()?;
                            }
                        }
                        continue;
                    }
                    if direct_method.is_none()
                        && let Some(m) = HttpMethod::parse(&key.to_string())
                        && !methods.contains(&m)
                    {
                        methods.push(m);
                    }
                    continue;
                }
                let _: proc_macro2::TokenTree = input.parse()?;
            }
            let Some(path) = path else {
                return Err(input.error("missing route path literal"));
            };
            Ok((path, methods))
        },
        tokens,
    )
}

fn extract_route_handlers(expr: &Expr, out: &mut Vec<(Option<HttpMethod>, Vec<String>)>) {
    match expr {
        Expr::Paren(p) => extract_route_handlers(&p.expr, out),
        Expr::Group(g) => extract_route_handlers(&g.expr, out),
        Expr::Call(call) => {
            if let Expr::Path(func) = call.func.as_ref()
                && func.qself.is_none()
                && let Some(last) = func.path.segments.last()
            {
                let name = identifier(&last.ident);
                // Axum `on(MethodFilter::GET, handler)`.
                if name == "on"
                    && call.args.len() >= 2
                    && let Some(method) = extract_method_ident_from_expr(&call.args[0])
                    && let Some(handler) = route_handler_path(&call.args[1])
                {
                    out.push((Some(method), handler));
                    return;
                }
                // Actix `web::to(handler)`.
                if name == "to"
                    && call.args.len() == 1
                    && func.path.segments.len() >= 2
                    && func.path.segments[func.path.segments.len() - 2].ident == "web"
                    && let Some(handler) = route_handler_path(&call.args[0])
                {
                    out.push((None, handler));
                    return;
                }
                // Axum `get(handler)` / `post(handler)` / ... / `any(handler)`.
                if let Some(arg0) = call.args.first() {
                    let method = if name == "any" {
                        Some(None)
                    } else {
                        HttpMethod::parse(&name).map(Some)
                    };
                    if let Some(method) = method
                        && let Some(handler) = route_handler_path(arg0)
                    {
                        out.push((method, handler));
                    }
                }
            }
        }
        Expr::MethodCall(call) => {
            let name = identifier(&call.method);
            // Actix `web::get().to(handler)` / `web::route().guard(guard::Get()).to(handler)`.
            if name == "to"
                && call.args.len() == 1
                && let Some(handler) = route_handler_path(&call.args[0])
                && let Some(methods) = extract_actix_route_builder_methods(&call.receiver)
            {
                if methods.is_empty() {
                    out.push((None, handler));
                } else {
                    for method in methods {
                        out.push((Some(method), handler.clone()));
                    }
                }
                return;
            }
            extract_route_handlers(&call.receiver, out);
            // Axum `.on(MethodFilter::POST, handler)`.
            if name == "on"
                && call.args.len() >= 2
                && let Some(method) = extract_method_ident_from_expr(&call.args[0])
                && let Some(handler) = route_handler_path(&call.args[1])
            {
                out.push((Some(method), handler));
                return;
            }
            // Axum `.post(handler)` / `.put(handler)` / ... / `.any(handler)`.
            let method = if name == "any" {
                Some(None)
            } else {
                HttpMethod::parse(&name).map(Some)
            };
            if let Some(method) = method
                && let Some(arg0) = call.args.first()
                && let Some(handler) = route_handler_path(arg0)
            {
                out.push((method, handler));
            }
        }
        _ => {}
    }
}

fn extract_actix_route_builder_methods(mut expr: &Expr) -> Option<Vec<HttpMethod>> {
    let mut methods = Vec::new();
    for _ in 0..16 {
        match unwrap_parens(expr) {
            Expr::Call(call) => {
                let Expr::Path(func) = call.func.as_ref() else {
                    return None;
                };
                if func.qself.is_some() {
                    return None;
                }
                let last = identifier(&func.path.segments.last()?.ident);
                let prev = (func.path.segments.len() >= 2)
                    .then(|| identifier(&func.path.segments[func.path.segments.len() - 2].ident));
                if call.args.is_empty()
                    && let Some(m) = HttpMethod::parse(&last)
                {
                    if !methods.contains(&m) {
                        methods.push(m);
                    }
                    return Some(methods);
                }
                if last == "method"
                    && call.args.len() == 1
                    && let Some(m) = extract_method_ident_from_expr(&call.args[0])
                {
                    if !methods.contains(&m) {
                        methods.push(m);
                    }
                    return Some(methods);
                }
                if call.args.is_empty()
                    && (last == "route" || (last == "new" && prev.as_deref() == Some("Route")))
                {
                    return Some(methods);
                }
                return None;
            }
            Expr::MethodCall(call) => {
                let name = identifier(&call.method);
                if name == "method"
                    && call.args.len() == 1
                    && let Some(m) = extract_method_ident_from_expr(&call.args[0])
                    && !methods.contains(&m)
                {
                    methods.push(m);
                } else if name == "guard"
                    && call.args.len() == 1
                    && let Expr::Call(guard_call) = unwrap_parens(&call.args[0])
                    && guard_call.args.is_empty()
                    && let Expr::Path(gpath) = guard_call.func.as_ref()
                    && gpath.qself.is_none()
                    && let Some(last) = gpath.path.segments.last()
                    && let Some(m) = HttpMethod::parse(&identifier(&last.ident))
                    && !methods.contains(&m)
                {
                    methods.push(m);
                }
                expr = &call.receiver;
            }
            _ => return None,
        }
    }
    None
}

fn extract_method_ident_from_expr(expr: &Expr) -> Option<HttpMethod> {
    match unwrap_parens(expr) {
        Expr::Path(path) if path.qself.is_none() => {
            let last = path.path.segments.last()?;
            HttpMethod::parse(&identifier(&last.ident))
        }
        _ => None,
    }
}

fn route_handler_path(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Path(path) if path.qself.is_none() => Some(path_parts(&path.path)),
        Expr::Paren(p) => route_handler_path(&p.expr),
        Expr::Group(g) => route_handler_path(&g.expr),
        _ => None,
    }
}

fn is_marker_trait_path(path: &syn::Path) -> bool {
    let Some(last) = path.segments.last() else {
        return true;
    };
    matches!(
        last.ident.to_string().as_str(),
        "Send" | "Sync" | "Sized" | "Unpin" | "Copy" | "UnwindSafe" | "RefUnwindSafe"
    )
}

fn is_common_std_trait_path(path: &[String]) -> bool {
    let Some(last) = path.last() else {
        return false;
    };
    matches!(
        last.as_str(),
        "Clone"
            | "Debug"
            | "Display"
            | "Default"
            | "PartialEq"
            | "Eq"
            | "PartialOrd"
            | "Ord"
            | "Hash"
            | "Error"
            | "Any"
            | "ToString"
            | "ToOwned"
            | "AsRef"
            | "AsMut"
            | "Borrow"
            | "BorrowMut"
            | "Deref"
            | "DerefMut"
            | "From"
            | "Into"
            | "TryFrom"
            | "TryInto"
            | "Iterator"
            | "IntoIterator"
            | "DoubleEndedIterator"
            | "ExactSizeIterator"
            | "Future"
            | "Read"
            | "Write"
            | "Seek"
            | "BufRead"
            | "Fn"
            | "FnMut"
            | "FnOnce"
            | "Drop"
    )
}

enum ProptestParam {
    Strategy { pat: Pat, strategy: Expr },
    Typed { pat: Pat, ty: Type },
}

struct ProptestFnEntry {
    attrs: Vec<syn::Attribute>,
    ident: syn::Ident,
    generics: syn::Generics,
    params: Vec<ProptestParam>,
    output: syn::ReturnType,
    body: syn::Block,
    is_async: bool,
    span: Span,
}

struct ProptestClosureEntry {
    config: Option<Expr>,
    params: Vec<ProptestParam>,
    body: syn::Block,
}

fn parse_proptest_params(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<ProptestParam>> {
    let mut params = Vec::new();
    while !input.is_empty() {
        let _ = syn::Attribute::parse_outer(input)?;
        let pat = Pat::parse_single(input)?;
        if input.peek(Token![in]) {
            let _: Token![in] = input.parse()?;
            let strategy: Expr = input.parse()?;
            params.push(ProptestParam::Strategy { pat, strategy });
        } else if input.peek(Token![:]) {
            let _: Token![:] = input.parse()?;
            let ty: Type = input.parse()?;
            params.push(ProptestParam::Typed { pat, ty });
        } else {
            return Err(input.error("expected `in` or `:` in proptest! parameter"));
        }
        if !input.is_empty() {
            let _: Token![,] = input.parse()?;
        }
    }
    Ok(params)
}

fn parse_proptest_fns(input: syn::parse::ParseStream<'_>) -> syn::Result<Vec<ProptestFnEntry>> {
    let _inner_attrs = syn::Attribute::parse_inner(input)?;
    let mut entries = Vec::new();
    while !input.is_empty() {
        let attrs = syn::Attribute::parse_outer(input)?;
        let vis: syn::Visibility = input.parse()?;
        let asyncness: Option<Token![async]> = input.parse()?;
        let fn_kw: Token![fn] = input.parse()?;
        let ident: syn::Ident = input.parse()?;
        let mut generics: syn::Generics = input.parse()?;
        let params_content;
        syn::parenthesized!(params_content in input);
        let params = parse_proptest_params(&params_content)?;
        let output: syn::ReturnType = input.parse()?;
        if input.peek(Token![where]) {
            generics.where_clause = Some(input.parse()?);
        }
        let body: syn::Block = input.parse()?;
        let start_span = attrs
            .first()
            .map(Spanned::span)
            .or_else(|| (!matches!(vis, syn::Visibility::Inherited)).then(|| vis.span()))
            .or_else(|| asyncness.map(|kw| kw.span))
            .unwrap_or(fn_kw.span);
        let span = start_span.join(body.span()).unwrap_or_else(|| ident.span());
        entries.push(ProptestFnEntry {
            attrs,
            ident,
            generics,
            params,
            output,
            body,
            is_async: asyncness.is_some(),
            span,
        });
    }
    Ok(entries)
}

fn parse_proptest_closure(input: syn::parse::ParseStream<'_>) -> syn::Result<ProptestClosureEntry> {
    let starts_closure = input.peek(Token![|])
        || input.peek(Token![||])
        || (input.peek(Token![move]) && (input.peek2(Token![|]) || input.peek2(Token![||])));
    let config = if !starts_closure {
        let cfg: Expr = input.parse()?;
        let _: Token![,] = input.parse()?;
        Some(cfg)
    } else {
        None
    };
    let _: Option<Token![move]> = input.parse()?;
    let params = if input.peek(Token![||]) {
        let _: Token![||] = input.parse()?;
        Vec::new()
    } else {
        let _: Token![|] = input.parse()?;
        let params = if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            parse_proptest_params(&content)?
        } else {
            let mut params = Vec::new();
            while !input.peek(Token![|]) {
                let _ = syn::Attribute::parse_outer(input)?;
                let pat = Pat::parse_single(input)?;
                if input.peek(Token![in]) {
                    let _: Token![in] = input.parse()?;
                    let strategy: Expr = input.parse()?;
                    params.push(ProptestParam::Strategy { pat, strategy });
                } else if input.peek(Token![:]) {
                    let _: Token![:] = input.parse()?;
                    let ty: Type = input.parse()?;
                    params.push(ProptestParam::Typed { pat, ty });
                } else {
                    return Err(input.error("expected `in` or `:` in proptest! closure parameter"));
                }
                if !input.peek(Token![|]) {
                    let _: Token![,] = input.parse()?;
                }
            }
            params
        };
        let _: Token![|] = input.parse()?;
        params
    };
    let body: syn::Block = input.parse()?;
    let _ = input.parse::<Option<Token![,]>>()?;
    if !input.is_empty() {
        return Err(input.error("unexpected trailing tokens in proptest! closure"));
    }
    Ok(ProptestClosureEntry {
        config,
        params,
        body,
    })
}

struct DieselTableRef {
    table_name: String,
    line: usize,
}

fn parse_diesel_table_macro(input: syn::parse::ParseStream<'_>) -> syn::Result<DieselTableRef> {
    while input.peek(Token![use]) || (input.peek(Token![pub]) && input.peek2(Token![use])) {
        let _: syn::ItemUse = input.parse()?;
    }
    let attrs = syn::Attribute::parse_outer(input)?;
    let sql_name_attr = attrs.iter().find_map(|attr| {
        if attr.path().is_ident("sql_name")
            && let syn::Meta::NameValue(nv) = &attr.meta
        {
            expr_str_lit(&nv.value).map(|s| (s, attr.span().start().line))
        } else {
            None
        }
    });
    let first: syn::Ident = input.parse()?;
    let (schema, table_ident) = if input.peek(Token![.]) {
        let _: Token![.] = input.parse()?;
        let second: syn::Ident = input.parse()?;
        (Some(identifier(&first)), second)
    } else {
        (None, first)
    };
    if input.peek(syn::token::Paren) {
        let pk;
        syn::parenthesized!(pk in input);
        while !pk.is_empty() {
            let _: proc_macro2::TokenTree = pk.parse()?;
        }
    }
    let cols;
    syn::braced!(cols in input);
    let has_arrow_or_empty = cols.is_empty() || {
        let mut saw_arrow = false;
        while !cols.is_empty() {
            if cols.peek(Token![->]) {
                let _: Token![->] = cols.parse()?;
                saw_arrow = true;
            } else {
                let _: proc_macro2::TokenTree = cols.parse()?;
            }
        }
        saw_arrow
    };
    if !has_arrow_or_empty {
        return Err(input.error("expected Diesel column `->` mappings in table!"));
    }
    if !input.is_empty() {
        return Err(input.error("unexpected trailing tokens in diesel::table!"));
    }
    let (raw_table, line) = match sql_name_attr {
        Some((name, line)) => (name, line),
        None => (identifier(&table_ident), table_ident.span().start().line),
    };
    let table_name = match schema {
        Some(schema) if !raw_table.contains('.') => format!("{schema}.{raw_table}"),
        _ => raw_table,
    };
    Ok(DieselTableRef { table_name, line })
}

fn parse_sqlx_query_macro(input: syn::parse::ParseStream<'_>) -> syn::Result<(Expr, Vec<Expr>)> {
    let sql: Expr = input.parse()?;
    let mut args = Vec::new();
    while !input.is_empty() {
        let _: Token![,] = input.parse()?;
        if input.is_empty() {
            break;
        }
        args.push(input.parse::<Expr>()?);
    }
    Ok((sql, args))
}

fn parse_sqlx_query_as_macro(
    input: syn::parse::ParseStream<'_>,
) -> syn::Result<(Type, Expr, Vec<Expr>)> {
    let ty: Type = input.parse()?;
    let _: Token![,] = input.parse()?;
    let sql: Expr = input.parse()?;
    let mut args = Vec::new();
    while !input.is_empty() {
        let _: Token![,] = input.parse()?;
        if input.is_empty() {
            break;
        }
        args.push(input.parse::<Expr>()?);
    }
    Ok((ty, sql, args))
}

struct SeaOrmTableAttr {
    schema: Option<String>,
    table: Option<(String, usize)>,
}

fn parse_sea_orm_table_attr(tokens: proc_macro2::TokenStream) -> syn::Result<SeaOrmTableAttr> {
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| {
            let mut schema: Option<String> = None;
            let mut table: Option<(String, usize)> = None;
            while !input.is_empty() {
                if input.peek(Token![,]) {
                    let _: Token![,] = input.parse()?;
                    continue;
                }
                if input.peek(syn::Ident) {
                    let key: syn::Ident = input.parse()?;
                    if input.peek(Token![=]) {
                        let _: Token![=] = input.parse()?;
                        if key == "table_name"
                            && let Ok(lit) = input.parse::<syn::LitStr>()
                        {
                            table = Some((lit.value(), lit.span().start().line));
                        } else if key == "schema_name"
                            && let Ok(lit) = input.parse::<syn::LitStr>()
                        {
                            schema = Some(lit.value());
                        } else {
                            while !input.is_empty() && !input.peek(Token![,]) {
                                let _: proc_macro2::TokenTree = input.parse()?;
                            }
                        }
                        continue;
                    }
                }
                let _: proc_macro2::TokenTree = input.parse()?;
            }
            Ok(SeaOrmTableAttr { schema, table })
        },
        tokens,
    )
}

fn parse_diesel_table_attr(
    tokens: proc_macro2::TokenStream,
) -> syn::Result<Option<(String, usize)>> {
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| {
            let mut table: Option<(String, usize)> = None;
            while !input.is_empty() {
                if input.peek(Token![,]) {
                    let _: Token![,] = input.parse()?;
                    continue;
                }
                if input.peek(syn::Ident) {
                    let key: syn::Ident = input.parse()?;
                    if input.peek(Token![=]) {
                        let _: Token![=] = input.parse()?;
                        if key == "table_name" {
                            if input.peek(syn::LitStr) {
                                let lit: syn::LitStr = input.parse()?;
                                table = Some((lit.value(), lit.span().start().line));
                            } else if let Ok(path) = input.parse::<syn::Path>()
                                && let Some(last) = path.segments.last()
                            {
                                table =
                                    Some((identifier(&last.ident), last.ident.span().start().line));
                            }
                        } else {
                            while !input.is_empty() && !input.peek(Token![,]) {
                                let _: proc_macro2::TokenTree = input.parse()?;
                            }
                        }
                        continue;
                    }
                }
                let _: proc_macro2::TokenTree = input.parse()?;
            }
            Ok(table)
        },
        tokens,
    )
}

fn expr_static_str(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Str(s) => Some(s.value()),
            _ => None,
        },
        Expr::Paren(p) => expr_static_str(&p.expr),
        Expr::Group(g) => expr_static_str(&g.expr),
        Expr::Reference(r) => expr_static_str(&r.expr),
        Expr::Macro(mac)
            if mac
                .mac
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "concat") =>
        {
            let args = mac
                .mac
                .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                .ok()?;
            if args.is_empty() {
                return None;
            }
            let mut out = String::new();
            for arg in &args {
                out.push_str(&expr_str_lit(arg)?);
            }
            Some(out)
        }
        _ => None,
    }
}

fn is_sql_query_call_path(path: &syn::Path) -> bool {
    let Some(last) = path.segments.last() else {
        return false;
    };
    matches!(
        last.ident.to_string().as_str(),
        "query"
            | "query_as"
            | "query_scalar"
            | "raw_sql"
            | "query_with"
            | "query_as_with"
            | "query_scalar_with"
    )
}

fn is_sql_query_method(method: &str) -> bool {
    matches!(
        method,
        "execute"
            | "execute_batch"
            | "execute_raw"
            | "batch_execute"
            | "prepare"
            | "prepare_cached"
            | "prepare_typed"
            | "query"
            | "query_row"
            | "query_row_and_then"
            | "query_one"
            | "query_opt"
            | "query_raw"
            | "query_typed"
            | "simple_query"
            | "fetch"
            | "fetch_one"
            | "fetch_optional"
            | "fetch_all"
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SqlTokKind {
    Word,
    Quoted,
    Dot,
    LParen,
    RParen,
    Comma,
    Semi,
    Other,
}

struct SqlTok<'a> {
    kind: SqlTokKind,
    text: &'a str,
    line_offset: usize,
}

fn skip_sql_single_quoted(bytes: &[u8], start: usize, backslash_escapes: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if backslash_escapes && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_sql_quoted_ident(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_sql_dollar_tag(bytes: &[u8], start: usize) -> Option<&[u8]> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut i = start + 1;
    if i < bytes.len() && bytes[i] == b'$' {
        return Some(&bytes[start..=i]);
    }
    if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        return None;
    }
    i += 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    (bytes.get(i) == Some(&b'$')).then(|| &bytes[start..=i])
}

fn tokenize_sql_query(sql: &str) -> Vec<SqlTok<'_>> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line_offset = 0usize;
    let count_newlines = |slice: &[u8]| slice.iter().filter(|&&b| b == b'\n').count();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line_offset += 1;
            }
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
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
            line_offset += count_newlines(&bytes[start..i]);
            continue;
        }
        if b == b'\'' {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_single_quoted(bytes, i, false);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &sql[start..i],
                line_offset: tok_line,
            });
            continue;
        }
        if matches!(b, b'e' | b'E') && bytes.get(i + 1) == Some(&b'\'') {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_single_quoted(bytes, i + 1, true);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &sql[start..i],
                line_offset: tok_line,
            });
            continue;
        }
        if b == b'$'
            && let Some(tag_bytes) = parse_sql_dollar_tag(bytes, i)
            && let Ok(tag) = std::str::from_utf8(tag_bytes)
        {
            let start = i;
            let tok_line = line_offset;
            let inner = i + tag.len();
            i = sql[inner..]
                .find(tag)
                .map_or(len, |rel| inner + rel + tag.len());
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &sql[start..i],
                line_offset: tok_line,
            });
            continue;
        }
        if b == b'"' || b == b'`' {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_quoted_ident(bytes, i, b);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Quoted,
                text: &sql[start..i],
                line_offset: tok_line,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(SqlTok {
                kind: SqlTokKind::Word,
                text: &sql[start..i],
                line_offset,
            });
            continue;
        }
        let step = sql[i..].chars().next().map_or(1, char::len_utf8);
        let kind = if step == 1 {
            match b {
                b'.' => SqlTokKind::Dot,
                b'(' => SqlTokKind::LParen,
                b')' => SqlTokKind::RParen,
                b',' => SqlTokKind::Comma,
                b';' => SqlTokKind::Semi,
                _ => SqlTokKind::Other,
            }
        } else {
            SqlTokKind::Other
        };
        tokens.push(SqlTok {
            kind,
            text: &sql[i..i + step],
            line_offset,
        });
        i += step;
    }
    tokens
}

fn upper_sql_word<'a>(word: &str, buf: &'a mut [u8; 20]) -> Option<&'a str> {
    if word.len() > buf.len() || !word.is_ascii() {
        return None;
    }
    for (dst, src) in buf.iter_mut().zip(word.bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    std::str::from_utf8(&buf[..word.len()]).ok()
}

fn normalize_sql_table_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, part) in raw.split('.').enumerate() {
        if idx > 0 {
            out.push('.');
        }
        let cleaned = part.trim().trim_matches(['"', '`']);
        for ch in cleaned.chars() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn is_non_table_sql_word(word: &str) -> bool {
    let mut buf = [0u8; 20];
    let Some(upper) = upper_sql_word(word, &mut buf) else {
        return false;
    };
    matches!(
        upper,
        "SELECT"
            | "VALUES"
            | "LATERAL"
            | "ONLY"
            | "UNNEST"
            | "ROWS"
            | "TABLE"
            | "WHERE"
            | "SET"
            | "INTO"
            | "ON"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "FOR"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "RETURNING"
            | "WINDOW"
            | "STDIN"
            | "STDOUT"
            | "PROGRAM"
            | "CURRENT"
            | "DEFAULT"
            | "NULL"
            | "TRUE"
            | "FALSE"
            | "END"
            | "THEN"
            | "ELSE"
            | "LOOP"
            | "BEGIN"
            | "RETURN"
            | "IF"
            | "AND"
            | "OR"
            | "NOT"
            | "AS"
            | "BY"
            | "IN"
            | "IS"
            | "LIKE"
            | "ILIKE"
            | "BETWEEN"
            | "CASE"
            | "WHEN"
            | "CAST"
            | "EXISTS"
            | "DISTINCT"
            | "ALL"
            | "ANY"
            | "SOME"
            | "ASC"
            | "DESC"
            | "PRIMARY"
            | "FOREIGN"
            | "INDEX"
            | "CONSTRAINT"
            | "CHECK"
            | "UNIQUE"
            | "REFERENCES"
            | "CASCADE"
            | "RESTRICT"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "DELETE"
            | "UPDATE"
            | "INSERT"
            | "MERGE"
            | "REPLACE"
            | "TRUNCATE"
            | "WITH"
            | "RECURSIVE"
            | "MATERIALIZED"
            | "TEMP"
            | "TEMPORARY"
            | "VIEW"
            | "SCHEMA"
            | "DATABASE"
            | "FUNCTION"
            | "PROCEDURE"
            | "TRIGGER"
            | "TYPE"
            | "ENUM"
            | "DUAL"
            | "EXCLUDED"
            | "THE"
            | "THIS"
            | "THAT"
            | "FROM"
            | "AN"
            | "TO"
            | "OF"
            | "AT"
            | "IT"
            | "NO"
            | "MY"
            | "WE"
            | "US"
            | "BE"
            | "DO"
            | "SO"
            | "UP"
    )
}

fn is_sql_select_expr_keyword(word: &str) -> bool {
    let mut buf = [0u8; 20];
    let Some(upper) = upper_sql_word(word, &mut buf) else {
        return false;
    };
    matches!(
        upper,
        "DISTINCT"
            | "ALL"
            | "AS"
            | "CASE"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "AND"
            | "OR"
            | "NOT"
            | "IS"
            | "IN"
            | "NULL"
            | "TRUE"
            | "FALSE"
            | "LIKE"
            | "ILIKE"
            | "SIMILAR"
            | "TO"
            | "BETWEEN"
            | "CAST"
            | "OVER"
            | "FILTER"
            | "EXISTS"
            | "ANY"
            | "SOME"
            | "TOP"
            | "INTERVAL"
            | "COLLATE"
            | "AT"
            | "TIME"
            | "ZONE"
            | "EXTRACT"
            | "TRIM"
            | "SUBSTRING"
            | "OVERLAY"
            | "FROM"
            | "FOR"
            | "INTO"
    )
}

fn is_sql_clause_ender(word: &str) -> bool {
    let mut buf = [0u8; 20];
    let Some(upper) = upper_sql_word(word, &mut buf) else {
        return false;
    };
    matches!(
        upper,
        "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "FOR"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "WINDOW"
            | "SET"
            | "INTO"
            | "RETURNING"
            | "ON"
            | "USING"
            | "VALUES"
            | "END"
            | "THEN"
            | "ELSE"
            | "WHEN"
            | "QUALIFY"
            | "LOCK"
            | "WITH"
            | "PREWHERE"
            | "SETTINGS"
            | "FORMAT"
            | "INDEXED"
            | "USE"
            | "FORCE"
            | "IGNORE"
            | "TABLESAMPLE"
            | "STRAIGHT_JOIN"
            | "LATERAL"
    )
}

fn is_valid_sql_table_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let mut count = 0usize;
    let mut last = "";
    for part in &mut parts {
        count += 1;
        if count > 3 || part.len() < 2 {
            return false;
        }
        let bytes = part.as_bytes();
        if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
            return false;
        }
        if !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return false;
        }
        last = part;
    }
    count >= 1 && !is_non_table_sql_word(last)
}

fn sql_tok_is_kw(tokens: &[SqlTok<'_>], idx: usize, kw: &str) -> bool {
    tokens
        .get(idx)
        .is_some_and(|t| t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case(kw))
}

fn read_sql_object_ref(tokens: &[SqlTok<'_>], start: usize) -> Option<(String, usize, usize)> {
    let first = tokens.get(start)?;
    if !matches!(first.kind, SqlTokKind::Word | SqlTokKind::Quoted) {
        return None;
    }
    if first.kind == SqlTokKind::Word && is_non_table_sql_word(first.text) {
        return None;
    }
    let line_offset = first.line_offset;
    let mut name = normalize_sql_table_name(first.text);
    let mut idx = start + 1;
    let mut parts = 1usize;
    while tokens.get(idx).is_some_and(|t| t.kind == SqlTokKind::Dot) {
        let Some(next) = tokens.get(idx + 1) else {
            // Dangling period (e.g. prose sentence `"from orders."`) rejects this table ref.
            return None;
        };
        if !matches!(next.kind, SqlTokKind::Word | SqlTokKind::Quoted) || parts >= 3 {
            return None;
        }
        name.push('.');
        name.push_str(&normalize_sql_table_name(next.text));
        idx += 2;
        parts += 1;
    }
    is_valid_sql_table_name(&name).then_some((name, line_offset, idx))
}

fn sql_stmt_has_depth0_kw(tokens: &[SqlTok<'_>], from: usize, kw: &str) -> bool {
    let mut depth = 0usize;
    for tok in &tokens[from..] {
        match tok.kind {
            SqlTokKind::LParen => depth += 1,
            SqlTokKind::RParen => depth = depth.saturating_sub(1),
            SqlTokKind::Word if depth == 0 && tok.text.eq_ignore_ascii_case(kw) => return true,
            _ => {}
        }
    }
    false
}

fn validate_sql_statement(stmt: &[SqlTok<'_>]) -> bool {
    let Some(first) = stmt.first() else {
        return false;
    };
    if first.kind != SqlTokKind::Word {
        return false;
    }
    let mut buf = [0u8; 20];
    let Some(starter) = upper_sql_word(first.text, &mut buf) else {
        return false;
    };
    match starter {
        "SELECT" => {
            // Require a `FROM` clause and reject English prose runs of 3+ consecutive
            // bare non-SQL-keyword words in the SELECT projection list.
            let mut depth = 0usize;
            let mut bare_run = 0usize;
            let mut saw_from = false;
            for tok in &stmt[1..] {
                match tok.kind {
                    SqlTokKind::LParen => {
                        depth += 1;
                        bare_run = 0;
                    }
                    SqlTokKind::RParen => {
                        depth = depth.saturating_sub(1);
                        bare_run = 0;
                    }
                    SqlTokKind::Word if depth == 0 && tok.text.eq_ignore_ascii_case("FROM") => {
                        saw_from = true;
                        break;
                    }
                    SqlTokKind::Word if depth == 0 => {
                        if is_sql_select_expr_keyword(tok.text) {
                            bare_run = 0;
                        } else {
                            bare_run += 1;
                            if bare_run >= 3 {
                                return false;
                            }
                        }
                    }
                    _ if depth == 0 => bare_run = 0,
                    _ => {}
                }
            }
            saw_from
        }
        "WITH" => {
            // Require at least one `WITH [RECURSIVE] <cte> [(cols)] AS ([NOT] MATERIALIZED)? (`
            let mut j = 1usize;
            if sql_tok_is_kw(stmt, j, "RECURSIVE") {
                j += 1;
            }
            if !stmt
                .get(j)
                .is_some_and(|t| matches!(t.kind, SqlTokKind::Word | SqlTokKind::Quoted))
            {
                return false;
            }
            j += 1;
            if stmt.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen) {
                let mut depth = 1usize;
                j += 1;
                while j < stmt.len() && depth > 0 {
                    match stmt[j].kind {
                        SqlTokKind::LParen => depth += 1,
                        SqlTokKind::RParen => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
            }
            if !sql_tok_is_kw(stmt, j, "AS") {
                return false;
            }
            j += 1;
            if sql_tok_is_kw(stmt, j, "NOT") {
                j += 1;
            }
            if sql_tok_is_kw(stmt, j, "MATERIALIZED") {
                j += 1;
            }
            stmt.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen)
        }
        "INSERT" | "REPLACE" => {
            let mut cur = 1usize;
            if sql_tok_is_kw(stmt, cur, "OR") {
                cur += 2;
            } else if sql_tok_is_kw(stmt, cur, "IGNORE")
                || sql_tok_is_kw(stmt, cur, "LOW_PRIORITY")
                || sql_tok_is_kw(stmt, cur, "DELAYED")
                || sql_tok_is_kw(stmt, cur, "HIGH_PRIORITY")
            {
                cur += 1;
            }
            if !sql_tok_is_kw(stmt, cur, "INTO") {
                return false;
            }
            cur += 1;
            if sql_tok_is_kw(stmt, cur, "ONLY") {
                cur += 1;
            }
            let Some((_, _, after)) = read_sql_object_ref(stmt, cur) else {
                return false;
            };
            stmt.get(after).is_some_and(|t| {
                t.kind == SqlTokKind::LParen
                    || (t.kind == SqlTokKind::Word
                        && (t.text.eq_ignore_ascii_case("VALUES")
                            || t.text.eq_ignore_ascii_case("SELECT")
                            || t.text.eq_ignore_ascii_case("WITH")
                            || t.text.eq_ignore_ascii_case("DEFAULT")
                            || t.text.eq_ignore_ascii_case("SET")
                            || t.text.eq_ignore_ascii_case("AS")
                            || t.text.eq_ignore_ascii_case("ON")))
            })
        }
        "UPDATE" => sql_stmt_has_depth0_kw(stmt, 1, "SET"),
        "DELETE" => {
            if sql_tok_is_kw(stmt, 1, "FROM")
                || (sql_tok_is_kw(stmt, 1, "ONLY") && sql_tok_is_kw(stmt, 2, "FROM"))
            {
                true
            } else {
                // `DELETE alias FROM tbl alias WHERE ...`
                stmt.get(1).is_some_and(|t| t.kind == SqlTokKind::Word)
                    && sql_tok_is_kw(stmt, 2, "FROM")
                    && (sql_stmt_has_depth0_kw(stmt, 3, "WHERE")
                        || sql_stmt_has_depth0_kw(stmt, 3, "USING")
                        || sql_stmt_has_depth0_kw(stmt, 3, "JOIN")
                        || sql_stmt_has_depth0_kw(stmt, 3, "RETURNING"))
            }
        }
        "MERGE" => sql_tok_is_kw(stmt, 1, "INTO") && sql_stmt_has_depth0_kw(stmt, 2, "USING"),
        "TRUNCATE" => {
            let mut cur = 1usize;
            if sql_tok_is_kw(stmt, cur, "TABLE") {
                cur += 1;
            }
            if sql_tok_is_kw(stmt, cur, "ONLY") {
                cur += 1;
            }
            let Some((_, _, after)) = read_sql_object_ref(stmt, cur) else {
                return false;
            };
            match stmt.get(after) {
                None => true,
                Some(t) => {
                    matches!(t.kind, SqlTokKind::Semi | SqlTokKind::Comma)
                        || (t.kind == SqlTokKind::Word
                            && (t.text.eq_ignore_ascii_case("RESTART")
                                || t.text.eq_ignore_ascii_case("CONTINUE")
                                || t.text.eq_ignore_ascii_case("CASCADE")
                                || t.text.eq_ignore_ascii_case("RESTRICT")))
                }
            }
        }
        "ALTER" | "DROP" => {
            sql_tok_is_kw(stmt, 1, "TABLE")
                || sql_tok_is_kw(stmt, 1, "VIEW")
                || (sql_tok_is_kw(stmt, 1, "MATERIALIZED") && sql_tok_is_kw(stmt, 2, "VIEW"))
        }
        "CREATE" => {
            let mut cur = 1usize;
            if sql_tok_is_kw(stmt, cur, "OR") && sql_tok_is_kw(stmt, cur + 1, "REPLACE") {
                cur += 2;
            }
            while sql_tok_is_kw(stmt, cur, "TEMP")
                || sql_tok_is_kw(stmt, cur, "TEMPORARY")
                || sql_tok_is_kw(stmt, cur, "UNLOGGED")
                || sql_tok_is_kw(stmt, cur, "MATERIALIZED")
            {
                cur += 1;
            }
            sql_tok_is_kw(stmt, cur, "TABLE") || sql_tok_is_kw(stmt, cur, "VIEW")
        }
        _ => false,
    }
}

fn sql_after_table_alias_ok(tokens: &[SqlTok<'_>], after: usize) -> (bool, usize) {
    let mut cur = after;
    if sql_tok_is_kw(tokens, cur, "AS") {
        if tokens
            .get(cur + 1)
            .is_some_and(|t| matches!(t.kind, SqlTokKind::Word | SqlTokKind::Quoted))
        {
            cur += 2;
        } else {
            return (false, after);
        }
    } else if tokens.get(cur).is_some_and(|t| {
        matches!(t.kind, SqlTokKind::Word | SqlTokKind::Quoted)
            && (t.kind == SqlTokKind::Quoted || !is_sql_clause_ender(t.text))
    }) {
        cur += 1;
    }
    let valid_next = match tokens.get(cur) {
        None => true,
        Some(t) => {
            matches!(
                t.kind,
                SqlTokKind::Semi | SqlTokKind::RParen | SqlTokKind::Comma
            ) || (t.kind == SqlTokKind::Word && is_sql_clause_ender(t.text))
        }
    };
    (valid_next, cur)
}

fn extract_sql_table_refs_from_stmt(
    tokens: &[SqlTok<'_>],
    out: &mut Vec<(String, usize)>,
    seen: &mut HashSet<(String, usize)>,
) {
    if !validate_sql_statement(tokens) {
        return;
    }
    // Pre-scan CTE names (`WITH [RECURSIVE] name [(cols)] AS ([NOT] MATERIALIZED)? (`).
    let mut ctes: HashSet<String> = HashSet::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if sql_tok_is_kw(tokens, i, "WITH") {
            let mut j = i + 1;
            if sql_tok_is_kw(tokens, j, "RECURSIVE") {
                j += 1;
            }
            while let Some(cte) = tokens.get(j) {
                if !matches!(cte.kind, SqlTokKind::Word | SqlTokKind::Quoted) {
                    break;
                }
                let cte_name = normalize_sql_table_name(cte.text);
                j += 1;
                if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen) {
                    let mut depth = 1usize;
                    j += 1;
                    while j < tokens.len() && depth > 0 {
                        match tokens[j].kind {
                            SqlTokKind::LParen => depth += 1,
                            SqlTokKind::RParen => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                }
                if sql_tok_is_kw(tokens, j, "AS") {
                    j += 1;
                    if sql_tok_is_kw(tokens, j, "NOT") {
                        j += 1;
                    }
                    if sql_tok_is_kw(tokens, j, "MATERIALIZED") {
                        j += 1;
                    }
                    if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen) {
                        ctes.insert(cte_name);
                        let mut depth = 1usize;
                        j += 1;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j].kind {
                                SqlTokKind::LParen => depth += 1,
                                SqlTokKind::RParen => depth -= 1,
                                _ => {}
                            }
                            j += 1;
                        }
                        if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                            j += 1;
                            continue;
                        }
                    }
                }
                break;
            }
        }
        i += 1;
    }

    let mut push_table = |name: String, line_off: usize| {
        if !ctes.contains(&name) && seen.insert((name.clone(), line_off)) {
            out.push((name, line_off));
        }
    };

    let mut non_table_from_depths: Vec<usize> = Vec::new();
    let mut paren_depth = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        match tok.kind {
            SqlTokKind::LParen => {
                paren_depth += 1;
                if idx > 0 && tokens[idx - 1].kind == SqlTokKind::Word {
                    let prev = tokens[idx - 1].text;
                    if prev.eq_ignore_ascii_case("EXTRACT")
                        || prev.eq_ignore_ascii_case("TRIM")
                        || prev.eq_ignore_ascii_case("SUBSTRING")
                        || prev.eq_ignore_ascii_case("OVERLAY")
                    {
                        non_table_from_depths.push(paren_depth);
                    }
                }
                idx += 1;
                continue;
            }
            SqlTokKind::RParen => {
                if non_table_from_depths.last() == Some(&paren_depth) {
                    non_table_from_depths.pop();
                }
                paren_depth = paren_depth.saturating_sub(1);
                idx += 1;
                continue;
            }
            SqlTokKind::Word => {}
            _ => {
                idx += 1;
                continue;
            }
        }

        let word = tok.text;
        let prev_word =
            (idx > 0 && tokens[idx - 1].kind == SqlTokKind::Word).then(|| tokens[idx - 1].text);

        if word.eq_ignore_ascii_case("FROM") {
            let in_non_table_expr = non_table_from_depths.last() == Some(&paren_depth);
            let is_distinct_from = prev_word.is_some_and(|w| w.eq_ignore_ascii_case("DISTINCT"));
            if !in_non_table_expr && !is_distinct_from {
                let mut cur = idx + 1;
                loop {
                    while sql_tok_is_kw(tokens, cur, "ONLY")
                        || sql_tok_is_kw(tokens, cur, "LATERAL")
                    {
                        cur += 1;
                    }
                    if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                        let is_call = tokens
                            .get(after)
                            .is_some_and(|t| t.kind == SqlTokKind::LParen);
                        let (next_ok, after_alias) = sql_after_table_alias_ok(tokens, after);
                        if !is_call && next_ok {
                            push_table(name, line_off);
                        }
                        cur = after_alias;
                        if tokens.get(cur).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                            cur += 1;
                            continue;
                        }
                    }
                    break;
                }
                idx = cur;
                continue;
            }
        } else if word.eq_ignore_ascii_case("JOIN") {
            let mut cur = idx + 1;
            while sql_tok_is_kw(tokens, cur, "ONLY") || sql_tok_is_kw(tokens, cur, "LATERAL") {
                cur += 1;
            }
            if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                let is_call = tokens
                    .get(after)
                    .is_some_and(|t| t.kind == SqlTokKind::LParen);
                let (next_ok, _) = sql_after_table_alias_ok(tokens, after);
                if !is_call && next_ok {
                    push_table(name, line_off);
                }
                idx = after;
                continue;
            }
        } else if word.eq_ignore_ascii_case("USING")
            && !tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind == SqlTokKind::LParen)
        {
            let mut cur = idx + 1;
            loop {
                while sql_tok_is_kw(tokens, cur, "ONLY") || sql_tok_is_kw(tokens, cur, "LATERAL") {
                    cur += 1;
                }
                if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                    let is_call = tokens
                        .get(after)
                        .is_some_and(|t| t.kind == SqlTokKind::LParen);
                    let (next_ok, after_alias) = sql_after_table_alias_ok(tokens, after);
                    if !is_call && next_ok {
                        push_table(name, line_off);
                    }
                    cur = after_alias;
                    if tokens.get(cur).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                        cur += 1;
                        continue;
                    }
                }
                break;
            }
            idx = cur;
            continue;
        } else if word.eq_ignore_ascii_case("INSERT") || word.eq_ignore_ascii_case("REPLACE") {
            let mut cur = idx + 1;
            if sql_tok_is_kw(tokens, cur, "OR") {
                cur += 2;
            } else if sql_tok_is_kw(tokens, cur, "IGNORE")
                || sql_tok_is_kw(tokens, cur, "LOW_PRIORITY")
                || sql_tok_is_kw(tokens, cur, "DELAYED")
                || sql_tok_is_kw(tokens, cur, "HIGH_PRIORITY")
            {
                cur += 1;
            }
            if sql_tok_is_kw(tokens, cur, "INTO") {
                cur += 1;
                if sql_tok_is_kw(tokens, cur, "ONLY") {
                    cur += 1;
                }
                if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                    push_table(name, line_off);
                    idx = after;
                    continue;
                }
            }
        } else if word.eq_ignore_ascii_case("MERGE") && sql_tok_is_kw(tokens, idx + 1, "INTO") {
            let mut cur = idx + 2;
            if sql_tok_is_kw(tokens, cur, "ONLY") {
                cur += 1;
            }
            if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                push_table(name, line_off);
                idx = after;
                continue;
            }
        } else if word.eq_ignore_ascii_case("UPDATE")
            && !prev_word.is_some_and(|w| {
                ["FOR", "DO", "ON", "BEFORE", "AFTER", "OF", "OR"]
                    .iter()
                    .any(|k| w.eq_ignore_ascii_case(k))
            })
        {
            let mut cur = idx + 1;
            if sql_tok_is_kw(tokens, cur, "ONLY") {
                cur += 1;
            }
            if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                push_table(name, line_off);
                idx = after;
                continue;
            }
        } else if word.eq_ignore_ascii_case("TRUNCATE") {
            let mut cur = idx + 1;
            if sql_tok_is_kw(tokens, cur, "TABLE") {
                cur += 1;
            }
            loop {
                if sql_tok_is_kw(tokens, cur, "ONLY") {
                    cur += 1;
                }
                if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                    push_table(name, line_off);
                    cur = after;
                    if tokens.get(cur).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                        cur += 1;
                        continue;
                    }
                }
                break;
            }
            idx = cur;
            continue;
        } else if (word.eq_ignore_ascii_case("ALTER") || word.eq_ignore_ascii_case("DROP"))
            && (sql_tok_is_kw(tokens, idx + 1, "TABLE")
                || sql_tok_is_kw(tokens, idx + 1, "VIEW")
                || (sql_tok_is_kw(tokens, idx + 1, "MATERIALIZED")
                    && sql_tok_is_kw(tokens, idx + 2, "VIEW")))
        {
            let mut cur = idx + 2 + usize::from(sql_tok_is_kw(tokens, idx + 1, "MATERIALIZED"));
            if sql_tok_is_kw(tokens, cur, "IF") && sql_tok_is_kw(tokens, cur + 1, "EXISTS") {
                cur += 2;
            }
            if sql_tok_is_kw(tokens, cur, "ONLY") {
                cur += 1;
            }
            if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                push_table(name, line_off);
                idx = after;
                continue;
            }
        } else if word.eq_ignore_ascii_case("CREATE") {
            let mut cur = idx + 1;
            if sql_tok_is_kw(tokens, cur, "OR") && sql_tok_is_kw(tokens, cur + 1, "REPLACE") {
                cur += 2;
            }
            while sql_tok_is_kw(tokens, cur, "TEMP")
                || sql_tok_is_kw(tokens, cur, "TEMPORARY")
                || sql_tok_is_kw(tokens, cur, "UNLOGGED")
                || sql_tok_is_kw(tokens, cur, "MATERIALIZED")
            {
                cur += 1;
            }
            if sql_tok_is_kw(tokens, cur, "TABLE") || sql_tok_is_kw(tokens, cur, "VIEW") {
                cur += 1;
                if sql_tok_is_kw(tokens, cur, "IF")
                    && sql_tok_is_kw(tokens, cur + 1, "NOT")
                    && sql_tok_is_kw(tokens, cur + 2, "EXISTS")
                {
                    cur += 3;
                }
                if let Some((name, line_off, after)) = read_sql_object_ref(tokens, cur) {
                    push_table(name, line_off);
                    idx = after;
                    continue;
                }
            }
        } else if word.eq_ignore_ascii_case("REFERENCES")
            && !sql_tok_is_kw(tokens, idx + 1, "ON")
            && let Some((name, line_off, after)) = read_sql_object_ref(tokens, idx + 1)
        {
            push_table(name, line_off);
            idx = after;
            continue;
        }
        idx += 1;
    }
}

fn extract_sql_table_refs(sql: &str) -> Vec<(String, usize)> {
    let tokens = tokenize_sql_query(sql);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stmt_start = 0usize;
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            SqlTokKind::LParen => depth += 1,
            SqlTokKind::RParen => depth = depth.saturating_sub(1),
            SqlTokKind::Semi if depth == 0 => {
                if stmt_start < idx {
                    extract_sql_table_refs_from_stmt(&tokens[stmt_start..idx], &mut out, &mut seen);
                }
                stmt_start = idx + 1;
            }
            _ => {}
        }
    }
    if stmt_start < tokens.len() {
        extract_sql_table_refs_from_stmt(&tokens[stmt_start..], &mut out, &mut seen);
    }
    out
}

fn is_test_attr_path(path: &syn::Path) -> bool {
    path.segments.last().is_some_and(|segment| {
        segment.ident == "test"
            || segment.ident == "rstest"
            || segment.ident == "test_case"
            || segment.ident == "quickcheck"
            || segment.ident == "wasm_bindgen_test"
            || segment.ident == "traced_test"
    })
}

fn is_test_meta(meta: &syn::Meta, depth: u8) -> bool {
    if is_test_attr_path(meta.path()) {
        return true;
    }
    if depth < 4
        && meta.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Ok(args) = list.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)
    {
        // First argument to `cfg_attr(pred, attr1, ...)` is the cfg predicate, never an applied attr.
        return args.iter().skip(1).any(|arg| is_test_meta(arg, depth + 1));
    }
    false
}

fn is_test(attributes: &[syn::Attribute]) -> bool {
    attributes
        .iter()
        .any(|attribute| is_test_meta(&attribute.meta, 0))
}

fn is_attr_last_ident(meta: &syn::Meta, target: &str, depth: u8) -> bool {
    if meta
        .path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == target)
    {
        return true;
    }
    if depth < 4
        && meta.path().is_ident("cfg_attr")
        && let syn::Meta::List(list) = meta
        && let Ok(args) = list.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)
    {
        return args
            .iter()
            .skip(1)
            .any(|arg| is_attr_last_ident(arg, target, depth + 1));
    }
    false
}

fn is_rstest_attr(attributes: &[syn::Attribute]) -> bool {
    attributes
        .iter()
        .any(|attr| is_attr_last_ident(&attr.meta, "rstest", 0))
}

fn is_fixture_attr(attributes: &[syn::Attribute]) -> bool {
    attributes
        .iter()
        .any(|attr| is_attr_last_ident(&attr.meta, "fixture", 0))
}

fn param_binding_ident(pat: &Pat) -> Option<&syn::Ident> {
    match pat {
        Pat::Ident(ident) => Some(&ident.ident),
        Pat::Paren(paren) => param_binding_ident(&paren.pat),
        Pat::Reference(reference) => param_binding_ident(&reference.pat),
        _ => None,
    }
}

fn is_rust_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "async"
            | "await"
            | "box"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "macro"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "raw"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "try"
            | "type"
            | "union"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "yield"
    )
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
            .map(|f| (f.name.as_str(), f.ty.path.join("::"), f.ty.wrappers.clone()))
            .collect();
        assert_eq!(
            holder_fields,
            [
                ("inner", "Inner".into(), vec![]),
                ("maybe", "Inner".into(), vec![Wrapper::Fallible]),
            ]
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
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            sym_ty("Holder::load"),
            Some(&TypeRef {
                path: vec!["Holder".into()],
                wrappers: vec![Wrapper::Fallible],
                key: None,
                err: None,
                bounds: vec![],
                is_async: true,
            })
        );
        assert_eq!(sym_ty("Holder::generic_ref"), None);
        assert_eq!(
            sym_ty("Alias"),
            Some(&TypeRef {
                path: vec!["Inner".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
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

    #[test]
    fn extracts_wrapper_types_constructors_passthroughs_and_collections() {
        let src = concat!(
            "use std::collections::HashMap;\n",
            "use std::sync::{Arc, Mutex, MutexGuard};\n",
            "pub struct Key;\n",
            "pub struct Val;\n",
            "pub struct Cache {\n",
            "    pub shared: Arc<Mutex<Val>>,\n",
            "    pub map: HashMap<Key, Vec<Val>>,\n",
            "    pub maybe_lock: Option<&'static Mutex<Val>>,\n",
            "}\n",
            "fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {\n",
            "    m.lock().unwrap_or_else(|e| e.into_inner())\n",
            "}\n",
            "fn exercise(cache: &Cache, slice: &[Val], sticky: Option<&Mutex<Val>>) -> Option<()> {\n",
            "    let guard = sticky?;\n",
            "    guard.lock().unwrap_or_else(|e| e.into_inner()).ping();\n",
            "    lock(&cache.shared).ping();\n",
            "    let built = Arc::new(Mutex::new(Val));\n",
            "    let cloned = Arc::clone(&built);\n",
            "    cloned.lock().unwrap().ping();\n",
            "    for item in slice { item.ping(); }\n",
            "    for (k, vs) in &cache.map { k.tag(); vs[0].ping(); }\n",
            "    slice.iter().map(|x| x.ping()).count();\n",
            "    let typed = Vec::<Val>::new();\n",
            "    typed[0].ping();\n",
            "    Some(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let cache_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "Cache")
            .unwrap();
        let field_ty = |name: &str| {
            &syntax
                .fields
                .iter()
                .find(|f| f.owner == cache_idx && f.name == name)
                .unwrap()
                .ty
        };
        assert_eq!(
            field_ty("shared"),
            &TypeRef {
                path: vec!["Val".into()],
                wrappers: vec![Wrapper::Arc, Wrapper::Mutex],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );
        assert_eq!(
            field_ty("map"),
            &TypeRef {
                path: vec!["Val".into()],
                wrappers: vec![Wrapper::Map, Wrapper::Collection],
                key: Some(Box::new(TypeRef {
                    path: vec!["Key".into()],
                    wrappers: vec![],
                    key: None,
                    err: None,
                    bounds: vec![],
                    is_async: false,
                })),
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );
        assert_eq!(
            field_ty("maybe_lock"),
            &TypeRef {
                path: vec!["Val".into()],
                wrappers: vec![Wrapper::Fallible, Wrapper::Mutex],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );

        let lock_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "lock")
            .unwrap();
        assert_eq!(
            syntax.passthroughs,
            vec![GenericPassthrough {
                symbol: lock_idx,
                param_wrappers: vec![Wrapper::Mutex],
                return_wrappers: vec![Wrapper::Guard],
                is_async: false,
            }]
        );

        let receiver_for = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == ref_idx)
                .unwrap()
        };

        // Line 15: `guard.lock().unwrap_or_else(...).ping()` where `guard = sticky?`
        let line15 = receiver_for(15, "ping");
        assert_eq!(
            line15.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Val".into()],
                wrappers: vec![Wrapper::Mutex],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            line15.steps,
            vec![
                ReceiverStep::Method("lock".into()),
                ReceiverStep::Method("unwrap_or_else".into()),
            ]
        );

        // Line 16: `lock(&cache.shared).ping()` records `CallWithArg`.
        let line16 = receiver_for(16, "ping");
        assert_eq!(
            line16.root,
            ReceiverRoot::CallWithArg {
                path: vec!["lock".into()],
                arg: Box::new(ReceiverExpr {
                    root: ReceiverRoot::Type(TypeRef {
                        path: vec!["Cache".into()],
                        wrappers: vec![],
                        key: None,
                        err: None,
                        bounds: vec![],
                        is_async: false,
                    }),
                    steps: vec![ReceiverStep::Field("shared".into())],
                }),
            }
        );

        // Line 20: `for item in slice { item.ping(); }`
        let line20 = receiver_for(20, "ping");
        assert_eq!(line20.steps, vec![ReceiverStep::IterElem]);

        // Line 21: `for (k, vs) in &cache.map { k.tag(); vs[0].ping(); }`
        let line21_k = receiver_for(21, "tag");
        assert_eq!(
            line21_k.steps,
            vec![
                ReceiverStep::Field("map".into()),
                ReceiverStep::IterElem,
                ReceiverStep::TupleField(0),
            ]
        );
        let line21_v = receiver_for(21, "ping");
        assert_eq!(
            line21_v.steps,
            vec![
                ReceiverStep::Field("map".into()),
                ReceiverStep::IterElem,
                ReceiverStep::TupleField(1),
                ReceiverStep::Index,
            ]
        );

        // Line 22: `slice.iter().map(|x| x.ping())`
        let line22 = receiver_for(22, "ping");
        assert_eq!(
            line22.steps,
            vec![
                ReceiverStep::Method("iter".into()),
                ReceiverStep::ClosureItem,
            ]
        );

        // Line 24: `let typed = Vec::<Val>::new(); typed[0].ping();`
        let line24 = receiver_for(24, "ping");
        assert_eq!(
            line24.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Val".into()],
                wrappers: vec![Wrapper::Collection],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(line24.steps, vec![ReceiverStep::Index]);
    }

    #[test]
    fn infers_enum_tuple_variants_and_smart_pointer_payloads_in_match() {
        let src = concat!(
            "pub struct BazelScan;\n",
            "pub struct MinitestScan;\n",
            "pub struct ArcScan;\n",
            "pub struct SharedScan;\n",
            "pub struct Scan { inner: RunnerScan }\n",
            "impl Scan {\n",
            "    pub fn observe(&mut self) {\n",
            "        match &mut self.inner {\n",
            "            RunnerScan::Bazel(s) => s.observe(),\n",
            "            RunnerScan::Minitest(s) => s.observe(),\n",
            "            RunnerScan::Shared(s) => s.lock().unwrap().observe(),\n",
            "            RunnerScan::Pair(a, .., b) => { a.observe(); b.observe(); }\n",
            "        }\n",
            "    }\n",
            "}\n",
            "// Declared after `impl Scan` to verify forward-reference pre-scanning.\n",
            "enum RunnerScan {\n",
            "    Bazel(Box<BazelScan>),\n",
            "    Minitest(MinitestScan),\n",
            "    Shared(std::sync::Arc<std::sync::Mutex<SharedScan>>),\n",
            "    Pair(ArcScan, u32, Box<BazelScan>),\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let direct_method_at = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };
        let chain_at = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| {
                    r.line == line
                        && r.kind == Kind::Method
                        && r.inferred_receiver
                        && r.path == [method]
                })
                .unwrap();
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == ref_idx)
                .unwrap()
        };

        // Line 9: `RunnerScan::Bazel(s) => s.observe()` -> `Box<BazelScan>` chain.
        let bazel_chain = chain_at(9, "observe");
        assert_eq!(
            bazel_chain.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["BazelScan".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert!(bazel_chain.steps.is_empty());

        // Line 10: `RunnerScan::Minitest(s) => s.observe()` -> direct `MinitestScan::observe`.
        assert!(direct_method_at(10, "MinitestScan", "observe"));

        // Line 11: `RunnerScan::Shared(s) => s.lock().unwrap().observe()` -> `Arc<Mutex<SharedScan>>`.
        let shared_chain = chain_at(11, "observe");
        assert_eq!(
            shared_chain.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["SharedScan".into()],
                wrappers: vec![Wrapper::Arc, Wrapper::Mutex],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            shared_chain.steps,
            vec![
                ReceiverStep::Method("lock".into()),
                ReceiverStep::Method("unwrap".into()),
            ]
        );

        // Line 12: `RunnerScan::Pair(a, .., b)` binds first to `ArcScan` and last to `Box<BazelScan>`.
        assert!(direct_method_at(12, "ArcScan", "observe"));
        let pair_b = chain_at(12, "observe");
        assert_eq!(
            pair_b.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["BazelScan".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
    }

    #[test]
    fn infers_enum_struct_variants_self_variants_and_at_bindings() {
        let src = concat!(
            "pub struct OrderClient;\n",
            "pub struct Request;\n",
            "pub struct Metric;\n",
            "pub enum Msg {\n",
            "    Order { client: OrderClient, payload: Request },\n",
            "    Ping(Box<Metric>),\n",
            "}\n",
            "impl Msg {\n",
            "    pub fn handle(&mut self) {\n",
            "        match self {\n",
            "            Self::Order { client, payload: ref mut req, .. } => {\n",
            "                client.send();\n",
            "                req.validate();\n",
            "            }\n",
            "            outer @ Self::Ping(m) => {\n",
            "                outer.tag();\n",
            "                m.record();\n",
            "            }\n",
            "        }\n",
            "    }\n",
            "    pub fn external(msg: Msg) {\n",
            "        if let Msg::Order { client, payload: req } = msg {\n",
            "            client.send();\n",
            "            req.validate();\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let has_direct = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };
        assert!(has_direct(12, "OrderClient", "send"));
        assert!(has_direct(13, "Request", "validate"));
        assert!(has_direct(16, "Msg", "tag"));
        assert!(has_direct(23, "OrderClient", "send"));
        assert!(has_direct(24, "Request", "validate"));

        let rec_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 17 && r.kind == Kind::Method && r.path == ["record"])
            .unwrap();
        let rec_chain = syntax
            .receivers
            .iter()
            .find(|rc| rc.reference == rec_ref)
            .unwrap();
        assert_eq!(
            rec_chain.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Metric".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
    }

    #[test]
    fn infers_if_let_while_let_let_else_and_let_chains_for_option_and_result() {
        let src = concat!(
            "pub struct Good;\n",
            "pub struct MyErr;\n",
            "pub struct Next;\n",
            "fn fetch() -> Result<Good, MyErr> { Err(MyErr) }\n",
            "fn next_good() -> Option<Good> { None }\n",
            "fn unit_err() -> Result<(), MyErr> { Err(MyErr) }\n",
            "fn exercise(opt: Option<Good>, mut res: Result<Good, MyErr>) {\n",
            "    if let Some(g) = &opt { g.ok_op(); }\n",
            "    if let Some(g) = opt.as_ref() { g.ok_op(); }\n",
            "    if let Ok(g) = res.as_mut() { g.ok_op(); }\n",
            "    if let Err(e) = &res { e.err_op(); }\n",
            "    if let Err(e) = res.as_ref() { e.err_op(); }\n",
            "    if let Some(e) = res.err() { e.err_op(); }\n",
            "    if let Some(g) = opt && let Some(n) = g.next_step() { n.go(); }\n",
            "    while let Some(g) = next_good() { g.ok_op(); }\n",
            "    let Err(e) = unit_err() else { return; };\n",
            "    e.err_op();\n",
            "    let Ok(g) = fetch() else { return; };\n",
            "    g.ok_op();\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let has_direct = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };
        let chain_at = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == ref_idx)
                .unwrap()
        };

        // `unit_err` records `TypeRef` with empty ok path and `err = Some(MyErr)`.
        let unit_err_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "unit_err")
            .unwrap();
        let unit_err_ty = &syntax
            .symbol_types
            .iter()
            .find(|st| st.symbol == unit_err_idx)
            .unwrap()
            .ty;
        assert_eq!(
            unit_err_ty,
            &TypeRef {
                path: vec![],
                wrappers: vec![Wrapper::Fallible],
                key: None,
                err: Some(Box::new(TypeRef {
                    path: vec!["MyErr".into()],
                    wrappers: vec![],
                    key: None,
                    err: None,
                    bounds: vec![],
                    is_async: false,
                })),
                bounds: vec![],
                is_async: false,
            }
        );

        // Direct unwrapping for `&opt` and `&res`.
        assert!(has_direct(8, "Good", "ok_op"));
        assert!(has_direct(11, "MyErr", "err_op"));

        // Deferred `.as_ref()` / `.as_mut()` / `.err()` chains preserve `err` and steps.
        assert_eq!(
            chain_at(9, "ok_op").steps,
            vec![ReceiverStep::Method("as_ref".into()), ReceiverStep::Unwrap]
        );
        assert_eq!(
            chain_at(10, "ok_op").steps,
            vec![ReceiverStep::Method("as_mut".into()), ReceiverStep::Unwrap]
        );
        assert_eq!(
            chain_at(12, "err_op").steps,
            vec![
                ReceiverStep::Method("as_ref".into()),
                ReceiverStep::UnwrapErr
            ]
        );
        assert_eq!(
            chain_at(13, "err_op").steps,
            vec![ReceiverStep::Method("err".into()), ReceiverStep::Unwrap]
        );

        // Chained `&&` let-chain propagates `g` into `g.next_step()` and `n` into body.
        assert!(has_direct(14, "Good", "next_step"));
        let chain14 = chain_at(14, "go");
        assert_eq!(
            chain14.steps,
            vec![
                ReceiverStep::Method("next_step".into()),
                ReceiverStep::Unwrap
            ]
        );

        // `while let` and `let ... else` calls.
        assert_eq!(
            chain_at(15, "ok_op").root,
            ReceiverRoot::Call(vec!["next_good".into()])
        );
        assert_eq!(chain_at(15, "ok_op").steps, vec![ReceiverStep::Unwrap]);
        assert_eq!(
            chain_at(17, "err_op").root,
            ReceiverRoot::Call(vec!["unit_err".into()])
        );
        assert_eq!(chain_at(17, "err_op").steps, vec![ReceiverStep::UnwrapErr]);
        assert_eq!(
            chain_at(19, "ok_op").root,
            ReceiverRoot::Call(vec!["fetch".into()])
        );
        assert_eq!(chain_at(19, "ok_op").steps, vec![ReceiverStep::Unwrap]);
    }

    #[test]
    fn infers_struct_tuple_struct_param_and_slice_pattern_destructuring() {
        let src = concat!(
            "pub struct Store;\n",
            "pub struct Cache;\n",
            "pub struct Item;\n",
            "pub struct Cfg { pub store: Store, pub cache: Cache }\n",
            "pub struct Pair(pub Store, pub Cache);\n",
            "fn from_param(Cfg { store, .. }: Cfg, (a, b): (Store, Cache)) {\n",
            "    store.save();\n",
            "    a.save();\n",
            "    b.flush();\n",
            "}\n",
            "fn destructure(cfg: Cfg, pair: Pair, items: &[Item]) {\n",
            "    let Cfg { store, cache: c, .. } = cfg;\n",
            "    store.save();\n",
            "    c.flush();\n",
            "    let Pair(s, ca) = pair;\n",
            "    s.save();\n",
            "    ca.flush();\n",
            "    let (x, y) = (Store, Cache);\n",
            "    x.save();\n",
            "    y.flush();\n",
            "    if let [first, rest @ .., last] = items {\n",
            "        first.process();\n",
            "        last.process();\n",
            "        rest[0].process();\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let has_direct = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };

        // Destructured function parameters.
        assert!(has_direct(7, "Store", "save"));
        assert!(has_direct(8, "Store", "save"));
        assert!(has_direct(9, "Cache", "flush"));

        // `let` struct & tuple-struct & tuple literal destructuring.
        assert!(has_direct(13, "Store", "save"));
        assert!(has_direct(14, "Cache", "flush"));
        assert!(has_direct(16, "Store", "save"));
        assert!(has_direct(17, "Cache", "flush"));
        let line19_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 19 && r.kind == Kind::Method && r.path == ["save"])
            .unwrap();
        assert_eq!(
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == line19_ref)
                .unwrap()
                .root,
            ReceiverRoot::Value(vec!["Store".into()])
        );
        let line20_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 20 && r.kind == Kind::Method && r.path == ["flush"])
            .unwrap();
        assert_eq!(
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == line20_ref)
                .unwrap()
                .root,
            ReceiverRoot::Value(vec!["Cache".into()])
        );

        // Slice pattern: `first` & `last` get `Item`, `rest @ ..` retains `&[Item]` so `rest[0]` indexes it.
        assert!(has_direct(22, "Item", "process"));
        assert!(has_direct(23, "Item", "process"));
        let line24_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 24 && r.kind == Kind::Method && r.path == ["process"])
            .unwrap();
        let line24_chain = syntax
            .receivers
            .iter()
            .find(|rc| rc.reference == line24_ref)
            .unwrap();
        assert_eq!(
            line24_chain.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Item".into()],
                wrappers: vec![Wrapper::Collection],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(line24_chain.steps, vec![ReceiverStep::Index]);
    }

    #[test]
    fn enforces_lexical_scoping_for_match_arms_guards_if_let_while_let_and_let_else() {
        let src = concat!(
            "pub struct Outer;\n",
            "pub struct Inner;\n",
            "pub enum Kind { One(Inner), Two }\n",
            "fn scoped(s: Outer, k: Kind, opt: Option<Inner>) {\n",
            "    match k {\n",
            "        Kind::One(s) if s.is_ready() => s.inner_op(),\n",
            "        Kind::Two => s.outer_op(),\n",
            "    }\n",
            "    s.outer_op();\n",
            "    if let Some(s) = opt {\n",
            "        s.inner_op();\n",
            "    } else {\n",
            "        s.outer_op();\n",
            "    }\n",
            "    while let Some(s) = opt {\n",
            "        s.inner_op();\n",
            "        break;\n",
            "    }\n",
            "    s.outer_op();\n",
            "    let Some(s) = opt else {\n",
            "        s.outer_op();\n",
            "        return;\n",
            "    };\n",
            "    s.inner_op();\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let direct_at = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };

        // Match arm 1 guard AND body see `Inner`; arm 2 and post-match see `Outer`.
        assert!(direct_at(6, "Inner", "is_ready"));
        assert!(direct_at(6, "Inner", "inner_op"));
        assert!(direct_at(7, "Outer", "outer_op"));
        assert!(direct_at(9, "Outer", "outer_op"));

        // `if let` sees `Inner` in `then`, `Outer` in `else`.
        assert!(direct_at(11, "Inner", "inner_op"));
        assert!(direct_at(13, "Outer", "outer_op"));

        // `while let` sees `Inner` inside loop, `Outer` after loop.
        assert!(direct_at(16, "Inner", "inner_op"));
        assert!(direct_at(19, "Outer", "outer_op"));

        // `let ... else` sees `Outer` in diverging `else`, `Inner` after statement.
        assert!(direct_at(21, "Outer", "outer_op"));
        assert!(direct_at(24, "Inner", "inner_op"));
    }

    #[test]
    fn or_patterns_bind_only_when_all_branches_agree_on_type() {
        let src = concat!(
            "pub struct Foo;\n",
            "pub struct Bar;\n",
            "fn x() {}\n",
            "pub enum Msg { A(Foo), B(Foo), C(Bar), D(Box<Foo>), E(Box<Foo>) }\n",
            "fn check(m: Msg) {\n",
            "    match m {\n",
            "        Msg::A(x) | Msg::B(x) => x.agreed(),\n",
            "        Msg::D(x) | Msg::E(x) => x.boxed_agreed(),\n",
            "        Msg::A(x) | Msg::C(x) => { let _ = x; x.disagreed(); }\n",
            "        _ => {}\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        // `Msg::A(x) | Msg::B(x)` agrees on `Foo`.
        assert!(syntax.references.iter().any(|r| {
            r.line == 7
                && r.kind == Kind::Method
                && !r.inferred_receiver
                && r.path == ["Foo", "agreed"]
        }));

        // `Msg::D(x) | Msg::E(x)` agrees on `Box<Foo>`.
        let boxed_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 8 && r.kind == Kind::Method && r.path == ["boxed_agreed"])
            .unwrap();
        assert_eq!(
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == boxed_ref)
                .unwrap()
                .root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Foo".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );

        // `Msg::A(x) | Msg::C(x)` disagrees (`Foo` vs `Bar`): `x` stays untyped (no receiver chain),
        // yet STILL shadows top-level `fn x()`!
        let disagreed_ref = syntax
            .references
            .iter()
            .position(|r| {
                r.line == 9
                    && r.kind == Kind::Method
                    && r.inferred_receiver
                    && r.path == ["disagreed"]
            })
            .unwrap();
        assert!(
            !syntax
                .receivers
                .iter()
                .any(|rc| rc.reference == disagreed_ref),
            "disagreeing or-pattern must not attach a receiver chain"
        );
        assert!(
            !syntax
                .references
                .iter()
                .any(|r| r.line == 9 && r.path == ["x"]),
            "disagreeing or-pattern must still shadow `fn x()` as a local binding"
        );
    }

    #[test]
    fn ambiguous_unqualified_variants_require_scrutinee_disambiguation() {
        let src = concat!(
            "pub struct Foo;\n",
            "pub struct Bar;\n",
            "pub enum Alpha { Item(Foo), Unique(Foo) }\n",
            "pub enum Beta { Item(Bar) }\n",
            "pub struct Holder { a: Alpha, res: Result<Alpha, Beta> }\n",
            "fn get_alpha() -> Option<Alpha> { None }\n",
            "impl Holder {\n",
            "    fn disambiguated(&self) {\n",
            "        match &self.a {\n",
            "            Item(x) => x.run_foo(),\n",
            "            Unique(x) => x.run_foo(),\n",
            "        }\n",
            "        if let Some(Item(x)) = get_alpha() {\n",
            "            x.run_foo();\n",
            "        }\n",
            "        if let Err(Item(y)) = self.res.as_ref() {\n",
            "            y.run_bar();\n",
            "        }\n",
            "    }\n",
            "}\n",
            "fn unknown_scrutinee<T>(u: T) {\n",
            "    match u {\n",
            "        Item(x) => x.ambiguous_op(),\n",
            "        Unique(x) => x.unique_op(),\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let direct_at = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };

        // Scrutinee disambiguates `Item` via `&self.a`, `get_alpha()`, and `self.res.as_ref()` Err branch!
        assert!(direct_at(10, "Foo", "run_foo"));
        assert!(direct_at(11, "Foo", "run_foo"));
        assert!(direct_at(14, "Foo", "run_foo"));
        assert!(direct_at(17, "Bar", "run_bar"));

        // Unique same-file variant `Unique(x)` resolves even with unknown generic scrutinee `u: T`.
        assert!(direct_at(24, "Foo", "unique_op"));

        // Ambiguous `Item(x)` with unknown scrutinee `u: T` MUST remain unbound!
        let ambig_ref = syntax
            .references
            .iter()
            .position(|r| {
                r.line == 23
                    && r.kind == Kind::Method
                    && r.inferred_receiver
                    && r.path == ["ambiguous_op"]
            })
            .unwrap();
        assert!(
            !syntax.receivers.iter().any(|rc| rc.reference == ambig_ref),
            "ambiguous unqualified variant with unknown scrutinee must stay unbound"
        );
    }

    #[test]
    fn extracts_trait_impl_metadata_supertraits_and_trait_dispatch_receivers() {
        let src = concat!(
            "pub trait Base {\n",
            "    fn base(&self);\n",
            "}\n",
            "pub trait Scanner: Base + Send {\n",
            "    fn scan(&self);\n",
            "}\n",
            "pub trait Reporter {\n",
            "    fn report(&self);\n",
            "}\n",
            "pub struct Worker;\n",
            "impl Worker {\n",
            "    pub fn inherent_only(&self) {}\n",
            "}\n",
            "impl Scanner for Worker {\n",
            "    fn scan(&self) { self.inherent_only(); }\n",
            "}\n",
            "impl std::fmt::Display for Worker {\n",
            "    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }\n",
            "}\n",
            "impl<T> Reporter for T {\n",
            "    fn report(&self) {}\n",
            "}\n",
            "struct Holder<T: Scanner> {\n",
            "    scanner: T,\n",
            "    boxed: Box<dyn Scanner + Send>,\n",
            "}\n",
            "impl<T: Scanner> Holder<T> {\n",
            "    fn run_all(&self, direct: &T) {\n",
            "        self.scanner.scan();\n",
            "        self.boxed.scan();\n",
            "        direct.scan();\n",
            "    }\n",
            "}\n",
            "fn via_dyn(s: &dyn Scanner, b: Box<dyn Scanner + Send + Sync>, a: std::sync::Arc<dyn Scanner>) {\n",
            "    s.scan();\n",
            "    b.scan();\n",
            "    a.scan();\n",
            "}\n",
            "fn via_impl(s: impl Scanner + Reporter, r: &impl Scanner) {\n",
            "    s.scan();\n",
            "    s.report();\n",
            "    r.scan();\n",
            "}\n",
            "fn via_generic<T: Send + Scanner, U>(t: &T, u: &U) where U: Reporter + Scanner {\n",
            "    t.scan();\n",
            "    u.report();\n",
            "    u.scan();\n",
            "}\n",
            "fn make_dyn() -> Box<dyn Scanner> { todo!() }\n",
            "fn make_impl() -> impl Scanner { Worker }\n",
        );
        let syntax = parse(src).unwrap();

        // Supertrait `Scanner: Base + Send` skips marker `Send` and records `Base`.
        let scanner_idx = syntax
            .symbols
            .iter()
            .position(|s| s.kind == "trait" && s.name == "Scanner")
            .unwrap();
        assert_eq!(
            syntax.trait_supertraits,
            vec![TraitSupertrait {
                trait_symbol: scanner_idx,
                supertrait_path: vec!["Base".into()],
            }]
        );

        // `trait_impls` records trait impl blocks ONLY (never inherent `impl Worker`),
        // and clears `target_path` for blanket `impl<T> Reporter for T`.
        assert_eq!(syntax.trait_impls.len(), 3, "{:#?}", syntax.trait_impls);
        let worker_scan_idx = syntax
            .symbols
            .iter()
            .position(|s| s.path == ["Worker", "scan"])
            .unwrap();
        let worker_fmt_idx = syntax
            .symbols
            .iter()
            .position(|s| s.path == ["Worker", "fmt"])
            .unwrap();
        let blanket_report_idx = syntax
            .symbols
            .iter()
            .position(|s| s.path == ["T", "report"])
            .unwrap();
        assert_eq!(
            syntax.trait_impls[0],
            TraitImpl {
                module: vec![],
                from: None,
                trait_path: vec!["Scanner".into()],
                target_path: vec!["Worker".into()],
                methods: vec![worker_scan_idx],
            }
        );
        assert_eq!(
            syntax.trait_impls[1],
            TraitImpl {
                module: vec![],
                from: None,
                trait_path: vec!["std".into(), "fmt".into(), "Display".into()],
                target_path: vec!["Worker".into()],
                methods: vec![worker_fmt_idx],
            }
        );
        assert_eq!(
            syntax.trait_impls[2],
            TraitImpl {
                module: vec![],
                from: None,
                trait_path: vec!["Reporter".into()],
                target_path: vec![],
                methods: vec![blanket_report_idx],
            }
        );

        // Struct fields `Holder.scanner` (`T: Scanner`) and `Holder.boxed` (`Box<dyn Scanner + Send>`).
        let holder_idx = syntax
            .symbols
            .iter()
            .position(|s| s.kind == "struct" && s.name == "Holder")
            .unwrap();
        let field_ty = |name: &str| {
            &syntax
                .fields
                .iter()
                .find(|f| f.owner == holder_idx && f.name == name)
                .unwrap()
                .ty
        };
        assert_eq!(
            field_ty("scanner"),
            &TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );
        assert_eq!(
            field_ty("boxed"),
            &TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );

        // Return types `Box<dyn Scanner>` and `impl Scanner`.
        let sym_ty = |name: &str| {
            let idx = syntax.symbols.iter().position(|s| s.name == name).unwrap();
            &syntax
                .symbol_types
                .iter()
                .find(|st| st.symbol == idx)
                .unwrap()
                .ty
        };
        assert_eq!(
            sym_ty("make_dyn"),
            &TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );
        assert_eq!(
            sym_ty("make_impl"),
            &TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            }
        );

        // Receiver chains on `&dyn`, `Box<dyn>`, `Arc<dyn>`, `impl A + B`, `<T: Scanner>`, `where U: Reporter + Scanner`.
        let chain_at = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == ref_idx)
                .unwrap()
        };
        assert_eq!(
            chain_at(35, "scan").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            chain_at(36, "scan").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![Wrapper::Box],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            chain_at(37, "scan").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![Wrapper::Arc],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            chain_at(40, "scan").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Scanner".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![vec!["Reporter".into()]],
                is_async: false,
            })
        );
        assert_eq!(
            chain_at(45, "scan").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["T".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![vec!["Scanner".into()]],
                is_async: false,
            })
        );
        assert_eq!(
            chain_at(46, "report").root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["U".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![vec!["Reporter".into()], vec!["Scanner".into()]],
                is_async: false,
            })
        );
    }

    #[test]
    fn extracts_tokio_and_futures_select_join_and_try_join_with_local_types() {
        let src = concat!(
            "pub struct Order;\n",
            "pub struct Service;\n",
            "pub struct ErrKind;\n",
            "impl Service {\n",
            "    async fn fetch(&self) -> Order { Order }\n",
            "    async fn try_fetch(&self) -> Result<Order, ErrKind> { Ok(Order) }\n",
            "    async fn run(&self) {}\n",
            "}\n",
            "impl Order {\n",
            "    fn process(&self) {}\n",
            "    fn save(&self) {}\n",
            "}\n",
            "fn handle(_o: Order) {}\n",
            "fn fallback() {}\n",
            "fn is_ready() -> bool { true }\n",
            "async fn orchestrate(svc: &Service, other: &Service) -> Result<(), ErrKind> {\n",
            "    tokio::select! {\n",
            "        biased;\n",
            "        res = svc.fetch(), if is_ready() => {\n",
            "            res.process();\n",
            "            handle(res);\n",
            "        }\n",
            "        is_ready = other.fetch(), if is_ready() => {\n",
            "            is_ready.save();\n",
            "        }\n",
            "        else => fallback(),\n",
            "    }\n",
            "    let selected = tokio::select! {\n",
            "        o = svc.fetch() => o,\n",
            "        _ = other.run() => return Ok(()),\n",
            "    };\n",
            "    selected.save();\n",
            "    futures::select! {\n",
            "        res = svc.fetch().fuse() => res.process(),\n",
            "        complete => fallback(),\n",
            "    }\n",
            "    let (a, b) = tokio::join!(svc.fetch(), other.fetch());\n",
            "    a.process();\n",
            "    b.save();\n",
            "    let (c, d) = tokio::try_join!(svc.try_fetch(), other.try_fetch())?;\n",
            "    c.process();\n",
            "    d.save();\n",
            "    let _ = futures::join!(svc.run(), other.run());\n",
            "    let _ = futures::try_join!(svc.try_fetch(), other.try_fetch())?;\n",
            "    Ok(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let direct_at = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };
        let chain_at = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == ref_idx)
                .unwrap()
        };

        // Calls inside `tokio::select!` branches & preconditions.
        assert!(direct_at(19, "Service", "fetch"));
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Call && r.path == ["is_ready"])
                .count(),
            2,
            "both preconditions must call top-level `is_ready()`"
        );
        // `res` and shadowed `is_ready` inside arm bodies bind to `svc.fetch().await`.
        assert_eq!(
            chain_at(20, "process").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );
        assert!(
            syntax
                .references
                .iter()
                .any(|r| r.line == 21 && r.kind == Kind::Call && r.path == ["handle"])
        );
        assert!(
            !syntax
                .references
                .iter()
                .any(|r| r.line == 24 && r.path == ["is_ready"]),
            "arm-bound `is_ready` must shadow top-level `fn is_ready()`"
        );
        assert_eq!(
            chain_at(24, "save").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Call && r.path == ["fallback"])
                .count(),
            2
        );

        // Diverging arm skipped: `let selected = tokio::select! { ... }` infers `svc.fetch().await`.
        assert_eq!(
            chain_at(32, "save").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );

        // `futures::select!` strips `.fuse()` when inferring the arm pattern type.
        assert_eq!(
            chain_at(34, "process").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );

        // `tokio::join!` infers awaited tuple element receivers.
        assert_eq!(
            chain_at(38, "process").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );
        assert_eq!(
            chain_at(39, "save").steps,
            vec![ReceiverStep::Method("fetch".into()), ReceiverStep::Await]
        );

        // `tokio::try_join!(...)?` infers awaited + unwrapped tuple element receivers.
        assert_eq!(
            chain_at(41, "process").steps,
            vec![
                ReceiverStep::Method("try_fetch".into()),
                ReceiverStep::Await,
                ReceiverStep::Unwrap,
            ]
        );
        assert_eq!(
            chain_at(42, "save").steps,
            vec![
                ReceiverStep::Method("try_fetch".into()),
                ReceiverStep::Await,
                ReceiverStep::Unwrap,
            ]
        );

        // `futures::join!` and `futures::try_join!` preserve local receivers.
        assert!(direct_at(43, "Service", "run"));
        assert!(direct_at(44, "Service", "try_fetch"));
    }

    #[test]
    fn extracts_cfg_if_thread_local_and_lazy_static_items_and_calls() {
        let src = concat!(
            "use std::cell::{Cell, RefCell};\n",
            "pub struct Cache;\n",
            "pub struct Config;\n",
            "pub struct Service;\n",
            "impl Cache { fn new() -> Self { Cache } fn lookup(&self) {} }\n",
            "fn build_cfg() -> Config { Config }\n",
            "fn unix_helper() {}\n",
            "fn win_helper() {}\n",
            "cfg_if::cfg_if! {\n",
            "    if #[cfg(unix)] {\n",
            "        pub fn platform_init() { unix_helper(); }\n",
            "    } else if #[cfg(windows)] {\n",
            "        pub fn platform_init() { win_helper(); }\n",
            "    } else {\n",
            "        pub fn platform_init() {}\n",
            "    }\n",
            "}\n",
            "impl Service {\n",
            "    cfg_if::cfg_if! {\n",
            "        if #[cfg(unix)] {\n",
            "            pub fn poll(&self) { unix_helper(); }\n",
            "        } else {\n",
            "            pub fn poll(&self) { win_helper(); }\n",
            "        }\n",
            "    }\n",
            "}\n",
            "thread_local! {\n",
            "    pub static CELL: RefCell<Cache> = RefCell::new(Cache::new());\n",
            "    static FLAG: Cell<bool> = const { Cell::new(false) };\n",
            "}\n",
            "lazy_static::lazy_static! {\n",
            "    pub static ref CFG: Config = build_cfg();\n",
            "}\n",
            "fn run_all(svc: &Service) {\n",
            "    cfg_if::cfg_if! {\n",
            "        if #[cfg(unix)] {\n",
            "            svc.poll();\n",
            "        } else {\n",
            "            svc.poll();\n",
            "        }\n",
            "    }\n",
            "    CELL.with(|c| c.borrow().lookup());\n",
            "    CELL.with_borrow(|c| c.lookup());\n",
            "    CFG.timeout();\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        // `cfg_if!` emitted module-level `platform_init` symbols + `Service::poll` impl methods.
        assert_eq!(
            syntax
                .symbols
                .iter()
                .filter(|s| s.kind == "function" && s.name == "platform_init")
                .count(),
            3
        );
        assert_eq!(
            syntax
                .symbols
                .iter()
                .filter(|s| s.kind == "method" && s.path == ["Service", "poll"])
                .count(),
            2
        );
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Call && r.path == ["unix_helper"])
                .count(),
            2
        );
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Call && r.path == ["win_helper"])
                .count(),
            2
        );

        // Block-level `cfg_if!` preserves local variable `svc: &Service`.
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == ["Service", "poll"])
                .count(),
            2
        );

        // `thread_local!` emits `CELL` & `FLAG` static symbols with exact byte spans,
        // references `Cache`, calls `Cache::new()`, and does NOT emit a misleading `SymbolType`.
        let cell_idx = syntax
            .symbols
            .iter()
            .position(|s| s.kind == "static" && s.name == "CELL")
            .unwrap();
        assert!(src[syntax.symbols[cell_idx].bytes.clone()].starts_with("pub static CELL"));
        assert!(syntax.references.iter().any(|r| r.from == Some(cell_idx)
            && r.kind == Kind::Call
            && r.path == ["Cache", "new"]));
        assert!(
            !syntax.symbol_types.iter().any(|st| st.symbol == cell_idx),
            "thread_local! LocalKey must not record raw inner type as direct SymbolType"
        );

        // `CELL.with(|c| c.borrow().lookup())` and `CELL.with_borrow(|c| c.lookup())`.
        let with_lookup_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 42 && r.kind == Kind::Method && r.path == ["lookup"])
            .unwrap();
        let with_lookup_chain = syntax
            .receivers
            .iter()
            .find(|rc| rc.reference == with_lookup_ref)
            .unwrap();
        assert_eq!(
            with_lookup_chain.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["Cache".into()],
                wrappers: vec![Wrapper::RefCell],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert_eq!(
            with_lookup_chain.steps,
            vec![ReceiverStep::Method("borrow".into())]
        );
        assert!(syntax.references.iter().any(|r| {
            r.line == 43
                && r.kind == Kind::Method
                && !r.inferred_receiver
                && r.path == ["Cache", "lookup"]
        }));

        // `lazy_static!` emits `CFG` static symbol + `SymbolType(Config)` + `build_cfg()` call.
        let cfg_idx = syntax
            .symbols
            .iter()
            .position(|s| s.kind == "static" && s.name == "CFG")
            .unwrap();
        assert!(src[syntax.symbols[cfg_idx].bytes.clone()].starts_with("pub static ref CFG"));
        assert!(syntax.symbol_types.iter().any(|st| {
            st.symbol == cfg_idx
                && st.ty.path == ["Config"]
                && st.ty.wrappers.is_empty()
                && !st.ty.is_async
        }));
        assert!(
            syntax.references.iter().any(|r| r.from == Some(cfg_idx)
                && r.kind == Kind::Call
                && r.path == ["build_cfg"])
        );
        let cfg_timeout_ref = syntax
            .references
            .iter()
            .position(|r| r.line == 44 && r.kind == Kind::Method && r.path == ["timeout"])
            .unwrap();
        assert_eq!(
            syntax
                .receivers
                .iter()
                .find(|rc| rc.reference == cfg_timeout_ref)
                .unwrap()
                .root,
            ReceiverRoot::Value(vec!["CFG".into()])
        );
    }

    #[test]
    fn extracts_serde_json_tracing_log_and_named_format_args_without_false_edges() {
        let src = concat!(
            "pub struct Order;\n",
            "pub struct User;\n",
            "pub struct Status;\n",
            "fn compute_total(_o: &Order) -> u64 { 0 }\n",
            "fn count_items(_list: &[Order]) -> usize { 0 }\n",
            "fn compute() -> i32 { 1 }\n",
            "fn make_key() -> String { String::new() }\n",
            "fn detail(_o: &Order) -> &'static str { \"\" }\n",
            "// Decoy top-level items matching JSON `null`, tracing field keys, and format arg names.\n",
            "fn null() {}\n",
            "fn order_id() {}\n",
            "fn count() {}\n",
            "fn target() {}\n",
            "fn x() {}\n",
            "fn exercise(order: &Order, user: &User, status: &Status, list: &[Order], buf: &mut String) -> Result<(), ()> {\n",
            "    let _payload = serde_json::json!({\n",
            "        \"total\": compute_total(order),\n",
            "        \"user\": user.name(),\n",
            "        \"nested\": { \"items\": [order.code(), null], \"empty\": {} },\n",
            "        (make_key()): status.label(),\n",
            "    });\n",
            "    tracing::info!(order_id = %order.id(), count = count_items(list), \"processed\");\n",
            "    tracing::warn!(target: \"orders\", http.status = status.code(), \"http.method\" = %user.role(), \"warn\");\n",
            "    tracing::error!(?order, %user.name(), \"err\");\n",
            "    log::info!(target: \"orders\", order_id:% = order.id(), count:serde = count_items(list); \"done {}\", detail(order));\n",
            "    let _ = write!(buf, \"{x}\", x = compute());\n",
            "    let _ = writeln!(buf, \"{x}\", x = compute());\n",
            "    let _ = format_args!(\"{x}\", x = compute());\n",
            "    anyhow::ensure!(compute() > 0, \"{x}\", x = compute());\n",
            "    if false { anyhow::bail!(\"{x}\", x = compute()); }\n",
            "    Ok(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let has_direct = |line: usize, owner: &str, method: &str| {
            syntax.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };
        let has_call = |line: usize, name: &str| {
            syntax
                .references
                .iter()
                .any(|r| r.line == line && r.kind == Kind::Call && r.path == [name])
        };

        // `serde_json::json!` calls, direct local methods, and dynamic key expression.
        assert!(has_call(17, "compute_total"));
        assert!(has_direct(18, "User", "name"));
        assert!(has_direct(19, "Order", "code"));
        assert!(has_call(20, "make_key"));
        assert!(has_direct(20, "Status", "label"));

        // `tracing::*!` and `log::*!` structured fields preserve local receivers and calls.
        assert!(has_direct(22, "Order", "id"));
        assert!(has_call(22, "count_items"));
        assert!(has_direct(23, "Status", "code"));
        assert!(has_direct(23, "User", "role"));
        assert!(has_direct(24, "User", "name"));
        assert!(has_direct(25, "Order", "id"));
        assert!(has_call(25, "count_items"));
        assert!(has_call(25, "detail"));

        // `write!`, `writeln!`, `format_args!`, `anyhow::ensure!`, `anyhow::bail!` named args.
        assert!(has_call(26, "compute"));
        assert!(has_call(27, "compute"));
        assert!(has_call(28, "compute"));
        assert_eq!(
            syntax
                .references
                .iter()
                .filter(|r| r.line == 29 && r.kind == Kind::Call && r.path == ["compute"])
                .count(),
            2
        );
        assert!(has_call(30, "compute"));

        // Soundness: NO false references to `null`, `order_id`, `count`, `target`, or `x`!
        for decoy in ["null", "order_id", "count", "target", "x"] {
            assert!(
                !syntax.references.iter().any(|r| r.path == [decoy]),
                "unexpected false reference to decoy `{decoy}`: {:?}",
                syntax
                    .references
                    .iter()
                    .filter(|r| r.path == [decoy])
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn infers_async_move_tokio_spawn_and_future_output_receivers() {
        let src = concat!(
            "use std::future::Future;\n",
            "use std::pin::Pin;\n",
            "use std::sync::Arc;\n",
            "pub struct Order;\n",
            "pub struct MyErr;\n",
            "pub struct OrderService;\n",
            "impl OrderService {\n",
            "    pub async fn run(&self) -> Result<Order, MyErr> { Err(MyErr) }\n",
            "    pub fn fetch_impl(&self) -> impl Future<Output = Result<Order, MyErr>> + Send + '_ {\n",
            "        async { Err(MyErr) }\n",
            "    }\n",
            "    pub fn fetch_boxed(&self) -> Pin<Box<dyn Future<Output = Result<Order, MyErr>> + Send>> {\n",
            "        Box::pin(async { Err(MyErr) })\n",
            "    }\n",
            "    pub fn fetch_boxfut(&self) -> futures::future::BoxFuture<'_, Order> {\n",
            "        Box::pin(async { Order })\n",
            "    }\n",
            "}\n",
            "fn spawn_tokio(svc: Arc<OrderService>) -> tokio::task::JoinHandle<Order> {\n",
            "    tokio::spawn(async move { svc.run().await.unwrap() })\n",
            "}\n",
            "fn spawn_std_thread() -> std::thread::JoinHandle<Order> {\n",
            "    std::thread::spawn(|| Order)\n",
            "}\n",
            "async fn exercise(svc: Arc<OrderService>, fut: impl Future<Output = Result<Order, MyErr>>) -> Result<(), MyErr> {\n",
            "    let svc_cloned = svc.clone();\n",
            "    let handle = tokio::spawn(async move {\n",
            "        let order = svc_cloned.run().await?;\n",
            "        order.save();\n",
            "        Ok::<_, MyErr>(order)\n",
            "    });\n",
            "    let spawned = handle.await.unwrap()?;\n",
            "    spawned.audit();\n",
            "    let impl_res = svc.fetch_impl().await?;\n",
            "    impl_res.save();\n",
            "    let param_order = fut.await?;\n",
            "    param_order.save();\n",
            "    if let Err(err) = svc.fetch_impl().await {\n",
            "        err.log();\n",
            "    }\n",
            "    let unawaited = async move { svc.run().await };\n",
            "    unawaited.save();\n",
            "    Ok(())\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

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

        let expected_async_result = TypeRef {
            path: vec!["Order".into()],
            wrappers: vec![Wrapper::Fallible],
            key: None,
            err: Some(Box::new(TypeRef {
                path: vec!["MyErr".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })),
            bounds: vec![],
            is_async: true,
        };
        assert_eq!(
            sym_ty("OrderService::fetch_impl"),
            Some(&expected_async_result)
        );
        assert_eq!(
            sym_ty("OrderService::fetch_boxed"),
            Some(&expected_async_result)
        );
        assert_eq!(
            sym_ty("OrderService::fetch_boxfut"),
            Some(&TypeRef {
                path: vec!["Order".into()],
                wrappers: vec![],
                key: None,
                err: None,
                bounds: vec![],
                is_async: true,
            })
        );
        assert_eq!(
            sym_ty("spawn_tokio"),
            Some(&TypeRef {
                path: vec!["Order".into()],
                wrappers: vec![Wrapper::Fallible],
                key: None,
                err: None,
                bounds: vec![],
                is_async: true,
            })
        );
        // Soundness: `std::thread::JoinHandle<Order>` is NOT async!
        assert!(
            !sym_ty("spawn_std_thread").is_some_and(|t| t.is_async),
            "std::thread::JoinHandle must not be marked is_async"
        );

        let chain_at = |line: usize, method: &str| {
            let ref_idx = syntax
                .references
                .iter()
                .position(|r| r.line == line && r.kind == Kind::Method && r.path == [method])
                .unwrap();
            syntax.receivers.iter().find(|rc| rc.reference == ref_idx)
        };

        // Line 20: `tokio::spawn(async move { svc.run().await.unwrap() })` keeps `Arc<OrderService>`.
        let line20 = chain_at(20, "run").unwrap();
        assert_eq!(
            line20.root,
            ReceiverRoot::Type(TypeRef {
                path: vec!["OrderService".into()],
                wrappers: vec![Wrapper::Arc],
                key: None,
                err: None,
                bounds: vec![],
                is_async: false,
            })
        );
        assert!(line20.steps.is_empty());

        // Line 28 & 29: `svc_cloned` inside `tokio::spawn(async move { ... })` retains `Arc<OrderService>.clone()`.
        let line28 = chain_at(28, "run").unwrap();
        assert_eq!(line28.steps, vec![ReceiverStep::Method("clone".into())]);
        let line29 = chain_at(29, "save").unwrap();
        assert_eq!(
            line29.steps,
            vec![
                ReceiverStep::Method("clone".into()),
                ReceiverStep::Method("run".into()),
                ReceiverStep::Await,
                ReceiverStep::Unwrap,
            ]
        );

        // Line 33: `handle.await.unwrap()?` unwraps JoinHandle + inner `Ok(order)`.
        let line33 = chain_at(33, "audit").unwrap();
        assert_eq!(
            line33.steps,
            vec![
                ReceiverStep::Method("clone".into()),
                ReceiverStep::Method("run".into()),
                ReceiverStep::Await,
                ReceiverStep::Unwrap,
                ReceiverStep::Wrap(Wrapper::Fallible),
                ReceiverStep::Wrap(Wrapper::Fallible),
                ReceiverStep::Method("unwrap".into()),
                ReceiverStep::Unwrap,
            ]
        );

        // Line 35: `svc.fetch_impl().await?` chains `[Method("fetch_impl"), Await, Unwrap]`.
        let line35 = chain_at(35, "save").unwrap();
        assert_eq!(
            line35.steps,
            vec![
                ReceiverStep::Method("fetch_impl".into()),
                ReceiverStep::Await,
                ReceiverStep::Unwrap,
            ]
        );

        // Line 37: `fut: impl Future<Output = Result<Order, MyErr>>` -> `fut.await?` resolves directly to `Order::save`.
        assert!(syntax.references.iter().any(|r| {
            r.line == 37
                && r.kind == Kind::Method
                && !r.inferred_receiver
                && r.path == ["Order", "save"]
        }));

        // Line 39: `if let Err(err) = svc.fetch_impl().await` preserves `UnwrapErr` on `fetch_impl`.
        let line39 = chain_at(39, "log").unwrap();
        assert_eq!(
            line39.steps,
            vec![
                ReceiverStep::Method("fetch_impl".into()),
                ReceiverStep::Await,
                ReceiverStep::UnwrapErr,
            ]
        );

        // Soundness: line 42 `unawaited.save()` must NOT receive a bogus receiver chain.
        assert!(
            chain_at(42, "save").is_none(),
            "unawaited async block must not expose output methods"
        );
    }

    #[test]
    fn extracts_modern_axum_actix_and_rocket_routes_and_nested_prefixes() {
        let src = concat!(
            "// Axum 0.7/0.8 + local variable & helper function `.nest` / `.merge`.\n",
            "fn axum_app() {\n",
            "    let local_orders = Router::new()\n",
            "        .route(\"/orders/{id}\", get(get_order).post(update_order))\n",
            "        .route(\"/files/{*rest}\", get(serve_file));\n",
            "    let v1 = Router::new().nest(\"/v1\", local_orders);\n",
            "    let _app = Router::new()\n",
            "        .nest(\"/api\", v1)\n",
            "        .nest(\"/api/v2\", helper_orders_router());\n",
            "}\n",
            "fn helper_orders_router() {\n",
            "    let _r = Router::new().route(\"/orders/:id\", patch(patch_order));\n",
            "}\n",
            "// Actix-web attributes, `web::scope`, and `web::resource`.\n",
            "#[get(\"/api/actix/{id:\\\\d+}\")]\n",
            "async fn actix_get() {}\n",
            "#[put(\"/api/actix/{id}\")]\n",
            "async fn actix_put() {}\n",
            "#[patch(\"/api/actix/{id}\")]\n",
            "async fn actix_patch() {}\n",
            "#[delete(\"/api/actix/{id}\")]\n",
            "async fn actix_delete() {}\n",
            "#[post(\"/submit\")]\n",
            "async fn scoped_submit() {}\n",
            "fn actix_app() {\n",
            "    let _app = App::new()\n",
            "        .service(\n",
            "            web::scope(\"/api/v1\")\n",
            "                .route(\"/orders\", web::get().to(list_orders))\n",
            "                .service(\n",
            "                    web::resource(\"/orders/{id}\")\n",
            "                        .route(web::get().to(get_order))\n",
            "                        .route(web::route().guard(guard::Delete()).to(delete_order)),\n",
            "                )\n",
            "                .service(scoped_submit),\n",
            "        );\n",
            "}\n",
            "// Rocket attributes & `.mount(\"/prefix\", routes![...])`.\n",
            "#[get(\"/api/rocket/<id>\")]\n",
            "fn rocket_get() {}\n",
            "#[post(\"/api/rocket\", data = \"<order>\", format = \"json\")]\n",
            "fn rocket_post() {}\n",
            "#[rocket::route(GET, uri = \"/api/search/<q>?<limit>\")]\n",
            "fn rocket_search() {}\n",
            "#[get(\"/items/<id>\")]\n",
            "fn mounted_item() {}\n",
            "fn rocket_app() {\n",
            "    let _r = rocket::build().mount(\"/api/v3\", routes![mounted_item]);\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let summary: Vec<(Option<HttpMethod>, String, String)> = syntax
            .routes
            .iter()
            .map(|r| {
                let handler = match &r.handler {
                    RouteHandler::Symbol(idx) => syntax.symbols[*idx].name.clone(),
                    RouteHandler::Path { path, .. } => path.join("::"),
                };
                (r.method, r.path.clone(), handler)
            })
            .collect();

        let expect = [
            // Axum chained local `.nest("/api", v1)` + Axum 0.8 `{id}` & `{*rest}`.
            (
                Some(HttpMethod::Get),
                "/api/v1/orders/:param".into(),
                "get_order".into(),
            ),
            (
                Some(HttpMethod::Post),
                "/api/v1/orders/:param".into(),
                "update_order".into(),
            ),
            (
                Some(HttpMethod::Get),
                "/api/v1/files/:param".into(),
                "serve_file".into(),
            ),
            // Axum same-file helper function `.nest("/api/v2", helper_orders_router())`.
            (
                Some(HttpMethod::Patch),
                "/api/v2/orders/:param".into(),
                "patch_order".into(),
            ),
            // Actix attributes (including regex param `{id:\d+}`).
            (
                Some(HttpMethod::Get),
                "/api/actix/:param".into(),
                "actix_get".into(),
            ),
            (
                Some(HttpMethod::Put),
                "/api/actix/:param".into(),
                "actix_put".into(),
            ),
            (
                Some(HttpMethod::Patch),
                "/api/actix/:param".into(),
                "actix_patch".into(),
            ),
            (
                Some(HttpMethod::Delete),
                "/api/actix/:param".into(),
                "actix_delete".into(),
            ),
            // Actix `web::scope` + `.route` + `web::resource` + `.service(scoped_submit)`.
            (
                Some(HttpMethod::Get),
                "/api/v1/orders".into(),
                "list_orders".into(),
            ),
            (
                Some(HttpMethod::Delete),
                "/api/v1/orders/:param".into(),
                "delete_order".into(),
            ),
            (
                Some(HttpMethod::Post),
                "/api/v1/submit".into(),
                "scoped_submit".into(),
            ),
            // Rocket attributes & `.mount("/api/v3", routes![mounted_item])`.
            (
                Some(HttpMethod::Get),
                "/api/rocket/:param".into(),
                "rocket_get".into(),
            ),
            (
                Some(HttpMethod::Post),
                "/api/rocket".into(),
                "rocket_post".into(),
            ),
            (
                Some(HttpMethod::Get),
                "/api/search/:param".into(),
                "rocket_search".into(),
            ),
            (
                Some(HttpMethod::Get),
                "/api/v3/items/:param".into(),
                "mounted_item".into(),
            ),
        ];

        for expected in &expect {
            assert!(
                summary.contains(expected),
                "missing expected route {expected:?} in {summary:#?}"
            );
        }
        // Unprefixed bare routes of nested/mounted sub-routers must be superseded (not duplicated).
        for unexpected in [
            "/orders/:param",
            "/v1/orders/:param",
            "/files/:param",
            "/submit",
            "/items/:param",
        ] {
            assert!(
                !summary.iter().any(|(_, path, _)| path == unexpected),
                "bare unprefixed route `{unexpected}` should have been superseded: {summary:#?}"
            );
        }
    }

    #[test]
    fn detects_modern_rust_test_attributes_and_proptest_macro_bodies() {
        let src = concat!(
            "pub struct Order;\n",
            "impl Order { pub fn check(&self) -> bool { true } }\n",
            "fn gen_amount() -> i32 { 42 }\n",
            "fn verify_total(_n: i32) -> bool { true }\n",
            "fn decoy_param() {}\n",
            "#[cfg(test)]\n",
            "fn helper_only_in_cfg_test() {}\n",
            "#[cfg_attr(test, allow(dead_code))]\n",
            "fn helper_cfg_attr_not_a_test() {}\n",
            "#[test]\n",
            "fn t_std() {}\n",
            "#[core::prelude::v1::test]\n",
            "fn t_core_prelude() {}\n",
            "#[tokio::test(flavor = \"multi_thread\")]\n",
            "async fn t_tokio() {}\n",
            "#[actix_rt::test]\n",
            "async fn t_actix_rt() {}\n",
            "#[actix_web::test]\n",
            "async fn t_actix_web() {}\n",
            "#[async_std::test]\n",
            "async fn t_async_std() {}\n",
            "#[smol_potat::test]\n",
            "async fn t_smol() {}\n",
            "#[sqlx::test(fixtures(\"orders\"))]\n",
            "async fn t_sqlx() {}\n",
            "#[rstest]\n",
            "fn t_rstest() {}\n",
            "#[rstest::rstest]\n",
            "fn t_rstest_qual() {}\n",
            "#[test_case(1, 2 => 3)]\n",
            "fn t_test_case() {}\n",
            "#[test_case::test_case(\"a\" => true)]\n",
            "fn t_test_case_qual() {}\n",
            "#[quickcheck]\n",
            "fn t_quickcheck() -> bool { true }\n",
            "#[wasm_bindgen_test]\n",
            "fn t_wasm() {}\n",
            "#[cfg_attr(target_arch = \"wasm32\", wasm_bindgen_test)]\n",
            "fn t_wasm_cfg_attr() {}\n",
            "#[traced_test]\n",
            "fn t_traced() {}\n",
            "#[cfg(test)]\n",
            "mod prop_suite {\n",
            "    use super::*;\n",
            "    proptest::proptest! {\n",
            "        #![proptest_config(ProptestConfig::with_cases(64))]\n",
            "        #[test]\n",
            "        fn prop_order_total(decoy_param in gen_amount(), order: Order) {\n",
            "            prop_assume!(decoy_param > 0);\n",
            "            prop_assert!(order.check());\n",
            "            prop_assert_eq!(verify_total(decoy_param), true);\n",
            "        }\n",
            "    }\n",
            "    #[test]\n",
            "    fn inline_proptest() {\n",
            "        proptest!(|(n in gen_amount())| {\n",
            "            prop_assert!(verify_total(n));\n",
            "        });\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let is_marked_test = |name: &str| {
            syntax
                .symbols
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing symbol `{name}`"))
                .test
        };

        for expected_test in [
            "t_std",
            "t_core_prelude",
            "t_tokio",
            "t_actix_rt",
            "t_actix_web",
            "t_async_std",
            "t_smol",
            "t_sqlx",
            "t_rstest",
            "t_rstest_qual",
            "t_test_case",
            "t_test_case_qual",
            "t_quickcheck",
            "t_wasm",
            "t_wasm_cfg_attr",
            "t_traced",
            "prop_order_total",
            "inline_proptest",
        ] {
            assert!(
                is_marked_test(expected_test),
                "`{expected_test}` must have test=true"
            );
        }

        // Negative checks: `#[cfg(test)]` and `#[cfg_attr(test, allow(...))]` are NOT test functions.
        assert!(!is_marked_test("helper_only_in_cfg_test"));
        assert!(!is_marked_test("helper_cfg_attr_not_a_test"));

        // `proptest!` function symbol has qualified module path, valid byte span,
        // visits strategy + `prop_assert*!` calls, resolves typed param `Order::check`,
        // and shadows strategy param `decoy_param` so it never links to `fn decoy_param`.
        let prop_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "prop_order_total")
            .unwrap();
        let prop_sym = &syntax.symbols[prop_idx];
        assert_eq!(prop_sym.path, ["prop_suite", "prop_order_total"]);
        assert!(src[prop_sym.bytes.clone()].starts_with("#[test]"));
        assert!(src[prop_sym.bytes.clone()].ends_with('}'));

        assert!(
            syntax.references.iter().any(|r| r.from == Some(prop_idx)
                && r.kind == Kind::Call
                && r.path == ["gen_amount"])
        );
        assert!(syntax.references.iter().any(|r| r.from == Some(prop_idx)
            && r.kind == Kind::Call
            && r.path == ["verify_total"]));
        assert!(syntax.references.iter().any(|r| r.from == Some(prop_idx)
            && r.kind == Kind::Method
            && !r.inferred_receiver
            && r.path == ["Order", "check"]));
        assert!(
            !syntax
                .references
                .iter()
                .any(|r| r.from == Some(prop_idx) && r.path == ["decoy_param"]),
            "proptest strategy param `decoy_param` must stay shadowed"
        );

        let inline_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "inline_proptest")
            .unwrap();
        assert!(syntax.references.iter().any(|r| r.from == Some(inline_idx)
            && r.kind == Kind::Call
            && r.path == ["gen_amount"]));
        assert!(syntax.references.iter().any(|r| r.from == Some(inline_idx)
            && r.kind == Kind::Call
            && r.path == ["verify_total"]));
    }

    #[test]
    fn extracts_sqlx_rusqlite_tokio_postgres_diesel_and_sea_orm_data_refs() {
        let src = concat!(
            "pub struct OrderRow;\n",
            "pub struct OrderId;\n",
            "impl OrderId { pub fn raw(&self) -> i64 { 1 } }\n",
            "const LOAD_INVOICE_SQL: &str = \"SELECT id FROM invoices WHERE id = $1\";\n",
            "diesel::table! {\n",
            "    orders (id) {\n",
            "        id -> Int4,\n",
            "        customer_id -> Int4,\n",
            "    }\n",
            "}\n",
            "diesel::table! {\n",
            "    use diesel::sql_types::*;\n",
            "    #[sql_name = \"purchase_orders\"]\n",
            "    public.legacy_orders (id) {\n",
            "        id -> Int4,\n",
            "    }\n",
            "}\n",
            "#[derive(Clone, Debug)]\n",
            "#[sea_orm(table_name = \"orders\")]\n",
            "pub struct OrderModel { pub id: i32 }\n",
            "#[sea_orm(schema_name = \"billing\", table_name = \"line_items\")]\n",
            "pub struct LineItemModel { pub id: i32 }\n",
            "#[diesel(table_name = crate::schema::shipments)]\n",
            "pub struct NewShipment { pub id: i32 }\n",
            "async fn run_queries(pool: &PgPool, conn: &Connection, client: &Client, oid: OrderId) {\n",
            "    let _ = sqlx::query!(\n",
            "        r#\"WITH recent AS (SELECT id, customer_id FROM orders WHERE active = true)\n",
            "           SELECT r.id, c.name, EXTRACT(YEAR FROM c.created_at)\n",
            "           FROM recent r\n",
            "           JOIN public.customers c ON c.id = r.customer_id\n",
            "           WHERE c.status IS DISTINCT FROM 'archived'\"#,\n",
            "        oid.raw()\n",
            "    );\n",
            "    let _ = sqlx::query_as!(OrderRow, \"SELECT id FROM order_items WHERE id = $1\", oid.raw());\n",
            "    let _ = sqlx::query_scalar!(\"SELECT count(*) FROM audit_logs\");\n",
            "    let _ = sqlx::query(\"DELETE FROM sessions WHERE expired = true\");\n",
            "    let _ = sqlx::query_as::<_, OrderRow>(\"INSERT INTO payments (order_id) VALUES ($1) ON CONFLICT DO UPDATE SET amt = EXCLUDED.amt\");\n",
            "    let _ = conn.execute(\"UPDATE inventory SET qty = qty - 1 WHERE sku = ?1\", rusqlite::params![oid.raw()]);\n",
            "    let _ = conn.prepare(\"SELECT id FROM warehouses WHERE active = 1 FOR UPDATE\");\n",
            "    let _ = conn.query_row(\"SELECT total FROM cart_items WHERE id = ?1\", [], |r| r.get(0));\n",
            "    let _ = client.query(LOAD_INVOICE_SQL, &[&oid.raw()]);\n",
            "    let batch_sql = \"MERGE INTO ledger USING staging_ledger ON ledger.id = staging_ledger.id WHEN MATCHED THEN DELETE\";\n",
            "    let _ = client.execute(batch_sql, &[]);\n",
            "}\n",
            "fn false_positive_guards(client: &Client) {\n",
            "    // Prose strings, short tokens, non-SQL calls, and non-Diesel macros must produce 0 Data refs.\n",
            "    let _ = client.execute(\"Update the user configuration\");\n",
            "    let _ = client.query(\"Select an item from the list\");\n",
            "    let _ = client.query(\"Select one two three from orders\");\n",
            "    let _ = client.execute(\"Delete all cached items from memory\");\n",
            "    let _ = client.prepare(\"Insert a value into the map\");\n",
            "    let _ = client.query(\"With this option enabled from config\");\n",
            "    let _ = client.query(\"SELECT * FROM a\");\n",
            "    let _ = client.query(\"SELECT * FROM orders.\");\n",
            "    let _ = client.query(\"SELECT * FROM dual\");\n",
            "    let _ = client.query(\"SELECT * FROM unnest($1::int[])\");\n",
            "    let _ = println!(\"SELECT * FROM secret_table\");\n",
            "    let mut batch_sql = \"SELECT * FROM mutable_ignored\";\n",
            "    let _ = client.execute(batch_sql, &[]);\n",
            "    batch_sql = \"\";\n",
            "    let _ = batch_sql;\n",
            "    table! { not_diesel (id) { plain_tokens_without_arrow } }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let data_refs_from = |owner_name: Option<&str>| -> Vec<String> {
            let owner_idx = owner_name.map(|name| {
                syntax
                    .symbols
                    .iter()
                    .position(|s| s.name == name)
                    .unwrap_or_else(|| panic!("missing symbol `{name}`"))
            });
            syntax
                .references
                .iter()
                .filter(|r| r.kind == Kind::Data && r.from == owner_idx)
                .map(|r| r.path.join("::"))
                .collect()
        };

        // Top-level `diesel::table!` macros.
        assert_eq!(
            data_refs_from(None),
            vec!["orders".to_owned(), "public.purchase_orders".to_owned()]
        );

        // SeaORM & Diesel struct attributes attach `Kind::Data` directly to the model struct.
        assert_eq!(data_refs_from(Some("OrderModel")), vec!["orders"]);
        assert_eq!(
            data_refs_from(Some("LineItemModel")),
            vec!["billing.line_items"]
        );
        assert_eq!(data_refs_from(Some("NewShipment")), vec!["shipments"]);

        // `sqlx::query*!`, `sqlx::query*()`, `rusqlite`, and `tokio_postgres` extract exact tables
        // while skipping CTE `recent`, `EXTRACT(... FROM ...)`, `IS DISTINCT FROM`, `DO UPDATE`, `FOR UPDATE`, `EXCLUDED`.
        let fn_tables = data_refs_from(Some("run_queries"));
        assert_eq!(
            fn_tables,
            vec![
                "orders",
                "public.customers",
                "order_items",
                "audit_logs",
                "sessions",
                "payments",
                "inventory",
                "warehouses",
                "cart_items",
                "invoices",
                "ledger",
                "staging_ledger",
            ]
        );

        // `sqlx::query_as!` also records `OrderRow` as a type reference and visits bind expr `oid.raw()`.
        let run_idx = syntax
            .symbols
            .iter()
            .position(|s| s.name == "run_queries")
            .unwrap();
        assert!(syntax.references.iter().any(|r| r.from == Some(run_idx)
            && r.kind == Kind::Reference
            && r.path == ["OrderRow"]));
        assert!(
            syntax
                .references
                .iter()
                .filter(|r| r.from == Some(run_idx)
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == ["OrderId", "raw"])
                .count()
                >= 3,
            "expected OrderId::raw calls inside sqlx::query!, sqlx::query_as!, and rusqlite::params!"
        );

        // Soundness: ZERO false positives on prose strings, short tokens, mutable vars, `dual`, `unnest`, `println!`, or non-Diesel `table!`.
        assert!(
            data_refs_from(Some("false_positive_guards")).is_empty(),
            "unexpected false Data refs: {:?}",
            data_refs_from(Some("false_positive_guards"))
        );
    }

    #[test]
    fn tonic_async_trait_matches_bare_impl_and_from_try_from_infer_receivers() {
        let bare = concat!(
            "pub trait OrderService {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr>;\n",
            "}\n",
            "pub struct MyOrderServer;\n",
            "impl OrderService for MyOrderServer {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr> {\n",
            "        self.persist(req).await\n",
            "    }\n",
            "}\n",
        );
        let tonic_decorated = concat!(
            "#[tonic::async_trait]\n",
            "pub trait OrderService {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr>;\n",
            "}\n",
            "pub struct MyOrderServer;\n",
            "#[tonic::async_trait]\n",
            "impl OrderService for MyOrderServer {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr> {\n",
            "        self.persist(req).await\n",
            "    }\n",
            "}\n",
        );
        let async_trait_decorated = concat!(
            "#[async_trait::async_trait(?Send)]\n",
            "pub trait OrderService {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr>;\n",
            "}\n",
            "pub struct MyOrderServer;\n",
            "#[async_trait(?Send)]\n",
            "impl OrderService for MyOrderServer {\n",
            "    async fn create_order(&self, req: CreateReq) -> Result<Order, MyErr> {\n",
            "        self.persist(req).await\n",
            "    }\n",
            "}\n",
        );

        let bare_syn = parse(bare).unwrap();
        let tonic_syn = parse(tonic_decorated).unwrap();
        let async_syn = parse(async_trait_decorated).unwrap();

        let sym_sig = |syn: &Syntax| -> Vec<(String, Vec<String>, bool)> {
            syn.symbols
                .iter()
                .map(|s| (s.kind.clone(), s.path.clone(), s.test))
                .collect()
        };
        assert_eq!(sym_sig(&tonic_syn), sym_sig(&bare_syn));
        assert_eq!(sym_sig(&async_syn), sym_sig(&bare_syn));
        assert_eq!(tonic_syn.trait_impls, bare_syn.trait_impls);
        assert_eq!(async_syn.trait_impls, bare_syn.trait_impls);
        assert_eq!(tonic_syn.symbol_types, bare_syn.symbol_types);
        assert_eq!(async_syn.symbol_types, bare_syn.symbol_types);
        assert_eq!(tonic_syn.trait_impls.len(), 1);
        assert_eq!(tonic_syn.trait_impls[0].trait_path, ["OrderService"]);
        assert_eq!(tonic_syn.trait_impls[0].target_path, ["MyOrderServer"]);

        // Now verify `From` / `TryFrom` / `Into` / `TryInto` receiver inference & soundness.
        let conv_src = concat!(
            "pub struct RawOrder;\n",
            "pub struct Order;\n",
            "pub struct ParseErr;\n",
            "pub struct ValidationErr;\n",
            "pub struct Single;\n",
            "impl Order { pub fn validate(&self) {} }\n",
            "impl Single { pub fn check(&self) {} }\n",
            "impl ValidationErr { pub fn log(&self) {} }\n",
            "impl From<RawOrder> for Order { fn from(_: RawOrder) -> Self { Order } }\n",
            "impl TryFrom<&str> for Order {\n",
            "    type Error = ParseErr;\n",
            "    fn try_from(_: &str) -> Result<Self, ParseErr> { Ok(Order) }\n",
            "}\n",
            "impl TryFrom<RawOrder> for Order {\n",
            "    type Error = ValidationErr;\n",
            "    fn try_from(_: RawOrder) -> Result<Self, ValidationErr> { Ok(Order) }\n",
            "}\n",
            "impl TryFrom<RawOrder> for Single {\n",
            "    type Error = ValidationErr;\n",
            "    fn try_from(_: RawOrder) -> Result<Self, ValidationErr> { Ok(Single) }\n",
            "}\n",
            "mod helpers { pub fn from(_: super::RawOrder) -> super::Single { super::Single } }\n",
            "fn exercise(raw: RawOrder) -> Result<(), ValidationErr> {\n",
            "    let a = Order::from(raw);\n",
            "    a.validate();\n",
            "    let b = Order::try_from(raw)?;\n",
            "    b.validate();\n",
            "    let c = <Order as From<RawOrder>>::from(raw);\n",
            "    c.validate();\n",
            "    let d = <Order as TryFrom<RawOrder>>::try_from(raw)?;\n",
            "    d.validate();\n",
            "    let e = Into::<Order>::into(raw);\n",
            "    e.validate();\n",
            "    let f = TryInto::<Order>::try_into(raw)?;\n",
            "    f.validate();\n",
            "    if let Ok(g) = Order::try_from(\"raw\") {\n",
            "        g.validate();\n",
            "    }\n",
            "    if let Err(err) = Single::try_from(raw) {\n",
            "        err.log();\n",
            "    }\n",
            "    let boxed = Box::from(Order);\n",
            "    boxed.validate();\n",
            "    let h = helpers::from(raw);\n",
            "    h.check();\n",
            "    // Soundness: bare `From::from` / `TryFrom::try_from` / unannotated `.into()` must stay untyped.\n",
            "    let ambig1 = From::from(raw);\n",
            "    ambig1.validate();\n",
            "    let ambig2 = TryFrom::try_from(raw)?;\n",
            "    ambig2.validate();\n",
            "    let ambig3 = raw.into();\n",
            "    ambig3.validate();\n",
            "    Ok(())\n",
            "}\n",
        );
        let conv = parse(conv_src).unwrap();

        let has_direct = |line: usize, owner: &str, method: &str| {
            conv.references.iter().any(|r| {
                r.line == line
                    && r.kind == Kind::Method
                    && !r.inferred_receiver
                    && r.path == [owner, method]
            })
        };

        // Lines 25, 27, 29, 31, 33, 35, 37: ALL `From`/`TryFrom`/`Into`/`TryInto` forms resolve directly to `Order::validate`!
        for line in [25, 27, 29, 31, 33, 35, 37] {
            assert!(
                has_direct(line, "Order", "validate"),
                "expected direct Order::validate on line {line}: {:?}",
                conv.references
                    .iter()
                    .filter(|r| r.line == line)
                    .collect::<Vec<_>>()
            );
        }

        // Line 40: unique same-file `Single::try_from` preserves `ValidationErr` in `Err(err)`!
        assert!(has_direct(40, "ValidationErr", "log"));

        // Line 43: `Box::from(Order)` wraps `Order` in `Wrapper::Box`.
        let boxed_ref = conv
            .references
            .iter()
            .position(|r| r.line == 43 && r.kind == Kind::Method && r.path == ["validate"])
            .unwrap();
        let boxed_chain = conv
            .receivers
            .iter()
            .find(|rc| rc.reference == boxed_ref)
            .unwrap();
        assert_eq!(boxed_chain.root, ReceiverRoot::Value(vec!["Order".into()]));
        assert_eq!(boxed_chain.steps, vec![ReceiverStep::Wrap(Wrapper::Box)]);

        // Line 45: lowercase module call `helpers::from(raw)` is NOT treated as type `helpers`.
        assert!(
            !conv
                .references
                .iter()
                .any(|r| r.line == 45 && r.path == ["helpers", "check"]),
            "lowercase module `helpers::from` must not infer `helpers` as receiver type"
        );

        // Lines 48, 50, 52: bare `From::from`, `TryFrom::try_from`, and unannotated `.into()` must stay untyped!
        for line in [48, 50, 52] {
            assert!(
                !conv
                    .references
                    .iter()
                    .any(|r| r.line == line && !r.inferred_receiver),
                "ambiguous conversion on line {line} must not emit direct receiver"
            );
            assert!(
                !conv.references.iter().any(|r| r.line == line
                    && (r.path.first().map(String::as_str) == Some("From")
                        || r.path.first().map(String::as_str) == Some("TryFrom"))),
                "bare trait call on line {line} must not fabricate `From`/`TryFrom` as target type"
            );
        }
    }

    #[test]
    fn proptest_move_closure_and_fallback_and_rstest_fixture_calls() {
        let src = concat!(
            "fn rate() -> u64 { 20 }\n",
            "fn vat(x: u64) -> u64 { x * rate() / 100 }\n",
            "fn gen_amount() -> u64 { 100 }\n",
            "#[fixture]\n",
            "fn base_fx() -> u64 { rate() }\n",
            "#[rstest::fixture]\n",
            "fn derived_fx(base_fx: u64) -> u64 { base_fx + 1 }\n",
            "#[rstest]\n",
            "fn checks_tax(fx_after: u64, derived_fx: u64, #[from(base_fx)] renamed: u64, #[case] base_fx: u64) {\n",
            "    assert!(fx_after + derived_fx + renamed + base_fx > 0);\n",
            "}\n",
            "#[fixture]\n",
            "fn fx_after() -> u64 { rate() }\n",
            "#[cfg(test)]\n",
            "mod nested {\n",
            "    use super::*;\n",
            "    #[rstest::rstest]\n",
            "    fn checks_from_parent(base_fx: u64, #[from(super::fx_after)] (a, _): (u64, u64)) {\n",
            "        assert_eq!(base_fx, a);\n",
            "    }\n",
            "    #[test]\n",
            "    fn prop_move_bare() {\n",
            "        proptest!(move |(x in gen_amount())| {\n",
            "            prop_assert!(vat(x) >= 0);\n",
            "        });\n",
            "    }\n",
            "    #[test]\n",
            "    fn prop_move_with_cfg() {\n",
            "        proptest!(ProptestConfig::with_cases(16), move |(x in gen_amount())| {\n",
            "            prop_assert!(vat(x) >= 0);\n",
            "        });\n",
            "    }\n",
            "    #[test]\n",
            "    fn prop_unparseable_fallback() {\n",
            "        proptest!(ProptestConfig::default(), move |(x in gen_amount())| prop_assert!(vat(x) >= 0));\n",
            "    }\n",
            "}\n",
        );
        let syntax = parse(src).unwrap();

        let calls_of = |fn_name: &str| -> Vec<Vec<String>> {
            let idx = syntax
                .symbols
                .iter()
                .position(|s| s.name == fn_name)
                .unwrap_or_else(|| panic!("missing symbol `{fn_name}`"));
            syntax
                .references
                .iter()
                .filter(|r| r.from == Some(idx) && r.kind == Kind::Call)
                .map(|r| r.path.clone())
                .collect()
        };

        // `#[fixture]` is not marked as a test, while `#[rstest]` is.
        assert!(
            !syntax
                .symbols
                .iter()
                .find(|s| s.name == "base_fx")
                .unwrap()
                .test
        );
        assert!(
            syntax
                .symbols
                .iter()
                .find(|s| s.name == "checks_tax")
                .unwrap()
                .test
        );
        assert!(
            syntax
                .symbols
                .iter()
                .find(|s| s.name == "checks_from_parent")
                .unwrap()
                .test
        );

        // Transitive fixture edge: `derived_fx` -> `base_fx` -> `rate`.
        assert!(calls_of("base_fx").contains(&vec!["rate".into()]));
        assert!(calls_of("derived_fx").contains(&vec!["base_fx".into()]));

        // `checks_tax` emits `Kind::Call` for forward-declared `fx_after`, `derived_fx`,
        // and `#[from(base_fx)]`, while `#[case] base_fx` does not emit a second duplicate call.
        let checks_tax_calls = calls_of("checks_tax");
        assert!(
            checks_tax_calls.contains(&vec!["fx_after".into()]),
            "{checks_tax_calls:?}"
        );
        assert!(
            checks_tax_calls.contains(&vec!["derived_fx".into()]),
            "{checks_tax_calls:?}"
        );
        assert_eq!(
            checks_tax_calls
                .iter()
                .filter(|p| *p == &vec!["base_fx".to_owned()])
                .count(),
            1,
            "#[case] base_fx must not emit an extra fixture call: {checks_tax_calls:?}"
        );

        // `checks_from_parent` resolves `base_fx` via `use super::*;` and `#[from(super::fx_after)]`.
        let parent_calls = calls_of("checks_from_parent");
        assert!(
            parent_calls.contains(&vec!["base_fx".into()]),
            "{parent_calls:?}"
        );
        assert!(
            parent_calls.contains(&vec!["super".into(), "fx_after".into()]),
            "{parent_calls:?}"
        );

        // All three `proptest!` forms (`move |...|`, `cfg, move |...|`, and unparseable fallback)
        // emit `Kind::Call` to both `gen_amount` and `vat`.
        for prop_fn in [
            "prop_move_bare",
            "prop_move_with_cfg",
            "prop_unparseable_fallback",
        ] {
            let calls = calls_of(prop_fn);
            assert!(
                calls.contains(&vec!["gen_amount".into()]),
                "{prop_fn} missing gen_amount call: {calls:?}"
            );
            assert!(
                calls.contains(&vec!["vat".into()]),
                "{prop_fn} missing vat call: {calls:?}"
            );
        }
    }
}
