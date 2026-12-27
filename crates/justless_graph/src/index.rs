use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use justless_core::text::source_digest;
use justless_core::workspace::{Location, Workspace, display_path, lock_state};
use justless_syntax::idl_graph::{self, IdlLanguage};
use justless_syntax::polyglot::{self, Grammar, Parsers};
use justless_syntax::rust_syntax::{
    self, GenericPassthrough, HttpMethod, Import, Kind, MAX_WRAPPERS, ReceiverChain, ReceiverExpr,
    ReceiverRoot, ReceiverStep, Reference, RouteHandler, Syntax, TypeRef, Wrapper,
};

/// Bumped whenever the extracted facts or the way they resolve change.
const FACTS_VERSION: u32 = 37;

/// The cache version. A build with only some grammars keeps caches of its own:
/// the top bit marks it, and the rest mixes the facts version with the 28-bit
/// grammar mask, since a 4-bit version field beside the mask ran out at 15.
pub const VERSION: u32 = if justless_syntax::polyglot::ENABLED_GRAMMARS_MASK
    == justless_syntax::polyglot::ALL_GRAMMARS_MASK
{
    FACTS_VERSION
} else {
    0x8000_0000
        | ((FACTS_VERSION.wrapping_mul(0x9E37_79B9)
            ^ justless_syntax::polyglot::ENABLED_GRAMMARS_MASK)
            & 0x7FFF_FFFF)
};

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    version: u32,
    files: BTreeMap<String, Parsed>,
    /// Binary or non-UTF-8 workspace files (`<= max_file_bytes`) skipped during
    /// indexing, keyed by workspace-relative path with their validated stamp so
    /// warm `Index::open` skips them without re-reading the file body.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    skipped_binaries: BTreeMap<String, FileStamp>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Parsed {
    digest: String,
    syntax: Syntax,
    error: Option<String>,
    foreign: Option<polyglot::Facts>,
    #[serde(default)]
    helm: Option<polyglot::HelmFacts>,
    #[serde(default)]
    idl: Option<idl_graph::IdlFacts>,
    /// Enclosing C++ namespace path (or `"::<anon>"` / `"::<static>"` internal-linkage
    /// sentinel) for C/C++ definitions, keyed by index in `foreign.definitions`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    cpp_namespaces: BTreeMap<usize, String>,
    fingerprint: Fingerprint,
    stamp: Option<FileStamp>,
}

impl Parsed {
    /// Whether a non-Rust file was parsed as source, successfully or not.
    fn structured(&self) -> bool {
        self.foreign.is_some() || self.helm.is_some() || self.idl.is_some() || self.error.is_some()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileStamp {
    pub device: u64,
    pub inode: u64,
    pub bytes: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

#[cfg(unix)]
pub fn file_stamp(metadata: &fs::Metadata) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    // Coarse file times can miss same-second edits. Hash those files as well.
    (metadata.ctime_nsec() != 0).then(|| FileStamp {
        device: metadata.dev(),
        inode: metadata.ino(),
        bytes: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

#[cfg(not(unix))]
pub fn file_stamp(_: &fs::Metadata) -> Option<FileStamp> {
    None
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Fingerprint([u64; 16]);

impl Fingerprint {
    pub fn new(text: &str) -> Self {
        let mut fingerprint = Self::default();
        for window in text.as_bytes().windows(3) {
            let mut hash = 2166136261u32;
            for byte in window {
                hash = (hash ^ u32::from(byte.to_ascii_lowercase())).wrapping_mul(16777619);
            }
            let bit = (hash >> 22) as usize;
            fingerprint.0[bit / 64] |= 1 << (bit % 64);
        }
        fingerprint
    }

    pub fn includes(self, query: Self) -> bool {
        self.0
            .into_iter()
            .zip(query.0)
            .all(|(file, term)| file & term == term)
    }
}

#[derive(Default)]
pub struct Refresh {
    pub parsed: usize,
    pub reused: usize,
    pub removed: usize,
    /// Files left out of the index, with the reason, such as their size.
    pub skipped: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct Definition {
    pub qualified: String,
    pub kind: String,
    pub location: Location,
    pub declaration: usize,
    pub test: bool,
}

#[derive(Clone, Debug)]
pub struct Edge {
    pub from: Option<usize>,
    pub to: usize,
    pub kind: Kind,
    pub location: Location,
    pub inferred: bool,
}

pub struct Index {
    pub definitions: Vec<Definition>,
    pub edges: Vec<Edge>,
    pub errors: BTreeMap<String, String>,
    pub refresh: Refresh,
    pub files: BTreeMap<String, String>,
    pub fingerprints: BTreeMap<String, Fingerprint>,
    /// How a command printed beside these results starts, so it reaches the same
    /// workspace. See [`Workspace::justless`].
    pub justless: String,
    by_file: BTreeMap<String, Vec<usize>>,
    by_name: BTreeMap<String, Vec<usize>>,
    incoming: Vec<Vec<usize>>,
    outgoing: Vec<Vec<usize>>,
    /// Methods declared in Rust external-trait `impl ExternalTrait for LocalType`
    /// blocks, mapping `method_def_id -> target_type_def_id`. Persisted in the
    /// fast binary graph section so warm opens match cold builds.
    external_trait_impls: BTreeMap<usize, usize>,
    /// The parsed files behind the index, kept to rebuild it with removed
    /// definitions restored. An index built that way has none.
    source: Option<Box<Source>>,
}

#[derive(Clone, Default)]
struct JsTsConfig {
    base_url: Option<String>,
    /// `(prefix, optional_suffix_after_wildcard, targets)`
    paths: Vec<(String, Option<String>, Vec<String>)>,
}

/// Non-Cargo project configuration parsed from workspace files (`go.mod`,
/// `tsconfig.json`, `jsconfig.json`) for polyglot module resolution.
#[derive(Clone, Default)]
struct ProjectConfigs {
    /// Module root directory (`""` for workspace root) -> Go module path.
    go_mods: BTreeMap<String, String>,
    /// Config directory -> `(is_tsconfig, parsed compilerOptions)`.
    js_configs: BTreeMap<String, (bool, JsTsConfig)>,
}

impl ProjectConfigs {
    fn insert(&mut self, file: &str, text: &str) {
        let Some(name) = Path::new(file).file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let dir = parent_dir_key(file).into_owned();
        match name {
            "go.mod" => {
                if let Some(module_path) = parse_go_mod_module(text) {
                    self.go_mods.insert(dir, module_path);
                }
            }
            "tsconfig.json" | "jsconfig.json" => {
                let is_ts = name == "tsconfig.json";
                if !is_ts
                    && self
                        .js_configs
                        .get(&dir)
                        .is_some_and(|(existing_ts, _)| *existing_ts)
                {
                    return;
                }
                if let Some(cfg) = parse_js_ts_config(text) {
                    self.js_configs.insert(dir, (is_ts, cfg));
                }
            }
            _ => {}
        }
    }

    fn go_mod_for<'a>(&'a self, file: &str) -> Option<(&'a str, &'a str)> {
        let dir = parent_dir_key(file);
        self.go_mods
            .iter()
            .filter(|(mod_dir, _)| dir_is_under(dir.as_ref(), mod_dir))
            .max_by_key(|(mod_dir, _)| mod_dir.len())
            .map(|(mod_dir, mod_path)| (mod_dir.as_str(), mod_path.as_str()))
    }

    fn js_config_for<'a>(&'a self, file: &str) -> Option<(&'a str, &'a JsTsConfig)> {
        let dir = parent_dir_key(file);
        self.js_configs
            .iter()
            .filter(|(cfg_dir, _)| dir_is_under(dir.as_ref(), cfg_dir))
            .max_by_key(|(cfg_dir, _)| cfg_dir.len())
            .map(|(cfg_dir, (_, cfg))| (cfg_dir.as_str(), cfg))
    }
}

fn dir_is_under(dir: &str, root: &str) -> bool {
    root.is_empty()
        || dir == root
        || dir
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_project_config(file: &str) -> bool {
    Path::new(file)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "Cargo.toml" | "go.mod" | "tsconfig.json" | "jsconfig.json"
            )
        })
}

fn parse_go_mod_module(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("module") else {
            continue;
        };
        if !rest.chars().next().is_some_and(char::is_whitespace) {
            continue;
        }
        let without_comment = rest.split("//").next().unwrap_or(rest).trim();
        let unquoted = without_comment
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                without_comment
                    .strip_prefix('`')
                    .and_then(|s| s.strip_suffix('`'))
            })
            .unwrap_or(without_comment)
            .trim_end_matches('/');
        if !unquoted.is_empty() {
            return Some(unquoted.to_owned());
        }
    }
    None
}

fn strip_jsonc(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        if in_str {
            out.push(b[i]);
            if b[i] == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
                continue;
            }
            in_str = b[i] != b'"';
            i += 1;
        } else if b[i] == b'"' {
            in_str = true;
            out.push(b[i]);
            i += 1;
        } else if b.get(i..i + 2) == Some(b"//") {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b.get(i..i + 2) == Some(b"/*") {
            i += 2;
            while i + 1 < b.len() && b.get(i..i + 2) != Some(b"*/") {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else {
            if matches!(b[i], b'}' | b']')
                && let Some(pos) = out.iter().rposition(|c| !c.is_ascii_whitespace())
                && out[pos] == b','
            {
                out.remove(pos);
            }
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

fn parse_js_ts_config(raw: &str) -> Option<JsTsConfig> {
    let val: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).ok()?;
    let opts = val.get("compilerOptions")?.as_object()?;
    let base_url = opts
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.replace('\\', "/").trim_matches('/').to_owned())
        .map(|s| if s == "." { String::new() } else { s });
    let mut paths = Vec::new();
    if let Some(map) = opts.get("paths").and_then(|v| v.as_object()) {
        for (pat, targets_val) in map {
            let Some(arr) = targets_val.as_array() else {
                continue;
            };
            let targets: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            if targets.is_empty() {
                continue;
            }
            if let Some((pfx, sfx)) = pat.split_once('*') {
                paths.push((pfx.to_owned(), Some(sfx.to_owned()), targets));
            } else {
                paths.push((pat.clone(), None, targets));
            }
        }
    }
    // Sort longest prefix first so more specific path aliases match before `@/*`.
    paths.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
    (base_url.is_some() || !paths.is_empty()).then_some(JsTsConfig { base_url, paths })
}

type LoadedSource = (
    Cache,
    BTreeMap<String, toml_edit::DocumentMut>,
    ProjectConfigs,
);

enum Source {
    Loaded {
        cache: Cache,
        manifests: BTreeMap<String, toml_edit::DocumentMut>,
        configs: ProjectConfigs,
    },
    Lazy {
        raw_bytes: Vec<u8>,
        grammars: BTreeMap<String, Grammar>,
        idl_languages: BTreeMap<String, IdlLanguage>,
        loaded: OnceLock<Option<LoadedSource>>,
    },
}

impl Source {
    fn load(
        &self,
    ) -> Option<(
        &Cache,
        &BTreeMap<String, toml_edit::DocumentMut>,
        &ProjectConfigs,
    )> {
        match self {
            Self::Loaded {
                cache,
                manifests,
                configs,
            } => Some((cache, manifests, configs)),
            Self::Lazy {
                raw_bytes, loaded, ..
            } => loaded
                .get_or_init(|| binary::decode_raw_section(raw_bytes).ok())
                .as_ref()
                .map(|(cache, manifests, configs)| (cache, manifests, configs)),
        }
    }

    fn grammar(&self, file: &str) -> Option<Grammar> {
        match self {
            Self::Loaded { cache, .. } => Some(cache.files.get(file)?.foreign.as_ref()?.grammar),
            Self::Lazy { grammars, .. } => grammars.get(file).copied(),
        }
    }

    fn idl_language(&self, file: &str) -> Option<IdlLanguage> {
        match self {
            Self::Loaded { cache, .. } => cache
                .files
                .get(file)
                .and_then(|parsed| parsed.idl.as_ref().map(|f| f.language))
                .or_else(|| IdlLanguage::for_file(file)),
            Self::Lazy { idl_languages, .. } => idl_languages
                .get(file)
                .copied()
                .or_else(|| IdlLanguage::for_file(file)),
        }
    }
}

/// A definition that a change removed, as the committed version of its file
/// declared it.
pub enum Removed {
    Rust(rust_syntax::Symbol),
    Foreign(polyglot::Definition),
}

/// Parsed files that replace their cached versions while an index is built,
/// with removed definitions appended after the file's own.
#[derive(Default)]
struct Overlay {
    files: BTreeMap<String, Parsed>,
    /// Per file, how many definitions it has of its own, and which removed
    /// definition each appended one restores.
    appended: BTreeMap<String, (usize, Vec<usize>)>,
}

impl Overlay {
    fn parsed<'a>(&'a self, cache: &'a Cache, file: &str) -> &'a Parsed {
        self.files.get(file).unwrap_or(&cache.files[file])
    }

    /// The removed definition behind the definition at `position` in `file`.
    fn restores(&self, file: &str, position: usize) -> Option<usize> {
        let (own, entries) = self.appended.get(file)?;
        entries.get(position.checked_sub(*own)?).copied()
    }
}

impl Index {
    /// An index of no files, for a command that runs without one, as `test` runs
    /// the command it was given when the index cannot open.
    pub fn empty(workspace: &Workspace) -> Self {
        Self {
            definitions: Vec::new(),
            edges: Vec::new(),
            errors: BTreeMap::new(),
            refresh: Refresh::default(),
            files: BTreeMap::new(),
            fingerprints: BTreeMap::new(),
            justless: workspace.justless(),
            by_file: BTreeMap::new(),
            by_name: BTreeMap::new(),
            incoming: Vec::new(),
            outgoing: Vec::new(),
            external_trait_impls: BTreeMap::new(),
            source: None,
        }
    }

    /// Whether `id` is a Rust method implementing an external trait on a local
    /// workspace type (e.g. `impl syn::visit::Visit for Extractor`).
    pub(crate) fn is_external_trait_impl(&self, id: usize) -> bool {
        self.external_trait_impls.contains_key(&id)
    }

    /// Whether `edge` is a C/C++ header declaration -> out-of-line
    /// implementation bridge emitted by [`Index::add_foreign`].
    pub(crate) fn is_c_cpp_header_impl_edge(&self, edge: &Edge) -> bool {
        if edge.kind != Kind::Method || edge.inferred {
            return false;
        }
        let Some(from_id) = edge.from else {
            return false;
        };
        if from_id == edge.to {
            return false;
        }
        let (Some(decl_def), Some(impl_def)) =
            (self.definitions.get(from_id), self.definitions.get(edge.to))
        else {
            return false;
        };
        is_c_cpp_header(&decl_def.location.file)
            && is_c_cpp_impl(&impl_def.location.file)
            && edge.location.file == impl_def.location.file
            && edge.location.start == impl_def.declaration
            && edge.location.end == impl_def.declaration
            && matches!(decl_def.kind.as_str(), "function" | "method")
            && matches!(impl_def.kind.as_str(), "function" | "method")
    }

    /// If `decl_id` is a C/C++ header declaration bridged to an unambiguous
    /// out-of-line implementation, returns the implementation's definition id.
    pub(crate) fn c_cpp_impl_of(&self, decl_id: usize) -> Option<usize> {
        let def = self.definitions.get(decl_id)?;
        if !is_c_cpp_header(&def.location.file) {
            return None;
        }
        self.outgoing(decl_id)
            .find(|edge| self.is_c_cpp_header_impl_edge(edge))
            .map(|edge| edge.to)
    }

    /// If `impl_id` is a C/C++ out-of-line implementation bridged from an
    /// unambiguous header declaration, returns the declaration's definition id.
    pub(crate) fn c_cpp_decl_of(&self, impl_id: usize) -> Option<usize> {
        let def = self.definitions.get(impl_id)?;
        if !is_c_cpp_impl(&def.location.file) {
            return None;
        }
        self.incoming(impl_id)
            .find(|edge| self.is_c_cpp_header_impl_edge(edge))
            .and_then(|edge| edge.from)
    }

    pub fn open(workspace: &Workspace) -> Result<Self> {
        workspace.prepare_state()?;
        let json_path = workspace.state.join("index.json");
        let bin_path = workspace.state.join("index.bin");
        // Writers replace the cache with an atomic rename, and every entry is
        // checked against its file before reuse, so reading needs no lock.
        let bin_bytes = read_bin_if_active(&bin_path, &json_path)?;
        let mut refresh = Refresh::default();
        let candidates = inputs(workspace, &mut refresh.skipped)?;
        let max_bytes = workspace.settings()?.max_file_bytes;

        // Warm fast path: if `.justless/index.bin` has a valid pre-assembled
        // graph and every workspace file matches its cached stamp, skip
        // decoding raw AST references and re-running the resolver.
        if let Some(bytes) = bin_bytes.as_deref()
            && let Ok(sections) = binary::split_sections(bytes)
            && sections.version == VERSION
            && let Some(mut index) = try_fast_open(
                workspace,
                &candidates,
                max_bytes,
                &refresh.skipped,
                sections,
            )
        {
            index.justless = workspace.justless();
            return Ok(index);
        }

        let (mut cache, migrated) = if bin_bytes.is_none()
            && !bin_path.exists()
            && !json_path.exists()
            && let Some(shared_seed) = read_worktree_seed_cache(workspace)
        {
            // Seed from the primary checkout's `.justless/index.bin` read-only;
            // every file is still checked against this worktree's own stamps/digests,
            // and the refreshed cache is written only to this worktree's `state`.
            (shared_seed, true)
        } else {
            load_raw_cache(bin_bytes.as_deref(), &json_path)?
        };
        let rebuild = cache.version != VERSION;
        if rebuild {
            cache = Cache {
                version: VERSION,
                files: BTreeMap::new(),
                skipped_binaries: BTreeMap::new(),
            };
        }
        let mut manifests = BTreeMap::new();
        let mut manifests_raw = BTreeMap::new();
        let mut configs = ProjectConfigs::default();
        let mut found = BTreeSet::new();
        let mut found_binaries = BTreeSet::new();
        let mut changed = rebuild || migrated;
        let mut parsers = Parsers::default();
        let helm_manifests = eligible_helm_manifests(workspace, &candidates, max_bytes);
        let helm_charts = polyglot::helm_chart_roots(&helm_manifests);
        let mut validator = FastPathValidator::new(workspace);
        for file in candidates {
            let (path, metadata) = match validator.validate(&file) {
                FastPathCheck::File(path, metadata) => (path, metadata),
                FastPathCheck::Skip => continue,
                FastPathCheck::Unreadable(error) => {
                    refresh.skipped.insert(file, format!("unreadable: {error}"));
                    continue;
                }
            };
            if metadata.len() > max_bytes {
                // Large binaries such as media are not text, whatever the limit.
                if !looks_binary(&path) && workspace.source_path(&file).is_ok() {
                    refresh.skipped.insert(
                        file,
                        format!(
                            "{} bytes, over max_file_bytes ({max_bytes})",
                            metadata.len()
                        ),
                    );
                }
                continue;
            }
            let stamp = file_stamp(&metadata);
            let config_file = is_project_config(&file);
            let cargo_manifest = Path::new(&file)
                .file_name()
                .is_some_and(|name| name == "Cargo.toml");
            let helm_role = polyglot::helm_file_role(&file, &helm_charts);
            let expected_chart = helm_role.as_ref().map(|(root, _)| root.as_str());
            if !config_file
                && stamp.is_some()
                && cache.files.get(&file).is_some_and(|parsed| {
                    parsed.stamp == stamp
                        && parsed.helm.as_ref().map(|h| h.chart_root.as_str()) == expected_chart
                })
            {
                refresh.reused += usize::from(is_rust(&file) || cache.files[&file].structured());
                found.insert(file);
                continue;
            }
            if !config_file
                && stamp.is_some()
                && cache.skipped_binaries.get(&file).copied() == stamp
            {
                found_binaries.insert(file);
                continue;
            }
            // Uncached, modified, or config file: validate exact workspace path
            // (including macOS ASCII case matching) before reading it.
            let Ok(path) = workspace.source_path(&file) else {
                continue;
            };
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    refresh.skipped.insert(file, format!("unreadable: {error}"));
                    continue;
                }
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                if let Some(stamp) = stamp {
                    if cache.skipped_binaries.insert(file.clone(), stamp) != Some(stamp) {
                        changed = true;
                    }
                    found_binaries.insert(file);
                }
                continue;
            };
            if text.contains('\0') {
                if let Some(stamp) = stamp {
                    if cache.skipped_binaries.insert(file.clone(), stamp) != Some(stamp) {
                        changed = true;
                    }
                    found_binaries.insert(file);
                }
                continue;
            }
            if cargo_manifest {
                if let Ok(document) = text.parse::<toml_edit::DocumentMut>() {
                    manifests.insert(file.clone(), document);
                    manifests_raw.insert(file.clone(), text.to_owned());
                }
            } else if config_file {
                configs.insert(&file, text);
                manifests_raw.insert(file.clone(), text.to_owned());
            }
            let digest = source_digest(&bytes);
            // Extensionless scripts, `.m` files, and OpenAPI specs need their text.
            let grammar = Grammar::detect(&file, text);
            let idl_lang = IdlLanguage::detect(&file, text);
            let structured =
                is_rust(&file) || grammar.is_some() || idl_lang.is_some() || helm_role.is_some();
            found.insert(file.clone());
            if let Some(parsed) = cache.files.get_mut(&file)
                && parsed.digest == digest
                && parsed.helm.as_ref().map(|h| h.chart_root.as_str()) == expected_chart
            {
                refresh.reused += usize::from(structured);
                if parsed.stamp != stamp {
                    parsed.stamp = stamp;
                    changed = true;
                }
                continue;
            }
            let (syntax, foreign, helm, idl, cpp_namespaces, error) = if is_rust(&file) {
                match rust_syntax::parse(text) {
                    Ok(syntax) => (syntax, None, None, None, BTreeMap::new(), None),
                    Err(error) => (
                        Syntax::default(),
                        None,
                        None,
                        None,
                        BTreeMap::new(),
                        Some(format!("line {}: {error}", error.span().start().line)),
                    ),
                }
            } else if let Some(grammar) = grammar {
                match parsers.parse_file(grammar, &file, text) {
                    Ok(facts) => {
                        let cpp_ns = if matches!(grammar, Grammar::C | Grammar::Cpp) {
                            extract_cpp_namespaces(text, &facts.definitions, is_c_cpp_impl(&file))
                        } else {
                            BTreeMap::new()
                        };
                        (Syntax::default(), Some(facts), None, None, cpp_ns, None)
                    }
                    Err(error) => (
                        Syntax::default(),
                        None,
                        None,
                        None,
                        BTreeMap::new(),
                        Some(error.to_string()),
                    ),
                }
            } else if let Some(idl_lang) = idl_lang {
                (
                    Syntax::default(),
                    None,
                    None,
                    Some(idl_graph::parse(idl_lang, text)),
                    BTreeMap::new(),
                    None,
                )
            } else if let Some((chart_root, role)) = helm_role {
                (
                    Syntax::default(),
                    None,
                    Some(polyglot::parse_helm(chart_root, role, text)),
                    None,
                    BTreeMap::new(),
                    None,
                )
            } else {
                (Syntax::default(), None, None, None, BTreeMap::new(), None)
            };
            cache.files.insert(
                file,
                Parsed {
                    digest,
                    syntax,
                    error,
                    foreign,
                    helm,
                    idl,
                    cpp_namespaces,
                    fingerprint: Fingerprint::new(text),
                    stamp,
                },
            );
            refresh.parsed += usize::from(structured);
            changed = true;
        }
        cache.files.retain(|file, parsed| {
            if found.contains(file) {
                return true;
            }
            changed = true;
            refresh.removed += usize::from(is_rust(file) || parsed.structured());
            false
        });
        let prev_skipped_binaries = cache.skipped_binaries.len();
        cache
            .skipped_binaries
            .retain(|file, _| found_binaries.contains(file));
        if cache.skipped_binaries.len() != prev_skipped_binaries {
            changed = true;
        }
        let (mut index, _) =
            Self::assemble(&cache, &manifests, &configs, refresh, &Overlay::default());
        if changed {
            // A writer that cannot get the lock still answers from what it parsed.
            match lock_state(&workspace.state.join("index.lock")) {
                Ok(_guard) => save_cache(&bin_path, &json_path, &cache, &manifests_raw, &index)?,
                Err(error) => eprintln!("justless: index cache not saved: {error:#}"),
            }
        }
        index.source = Some(Box::new(Source::Loaded {
            cache,
            manifests,
            configs,
        }));
        index.justless = workspace.justless();
        Ok(index)
    }

    /// This index rebuilt with each removed definition restored to its file,
    /// so references resolve as if it still existed, and the ids each one took
    /// there (several when its file belongs to several targets, none when it
    /// could not be restored). Lines of surviving code keep their numbers.
    /// The Rust files in `wider`, given with their current text, also yield the
    /// references inside every macro call that parses as expressions.
    pub fn with_removed(
        &self,
        removed: &[(&str, &Removed)],
        wider: &[(&str, &str)],
    ) -> Option<(Index, Vec<Vec<usize>>)> {
        let (cache, manifests, configs) = self.source.as_ref()?.load()?;
        let mut overlay = Overlay::default();
        for &(file, text) in wider {
            if let Some(cached) = cache.files.get(file)
                && cached.error.is_none()
                && is_rust(file)
                && let Ok(syntax) = rust_syntax::parse_macros(text)
            {
                let mut parsed = cached.clone();
                parsed.syntax = syntax;
                overlay.files.insert(file.to_owned(), parsed);
            }
        }
        for (entry, &(file, definition)) in removed.iter().enumerate() {
            let Some(cached) = cache.files.get(file) else {
                continue;
            };
            let parsed = overlay
                .files
                .entry(file.to_owned())
                .or_insert_with(|| cached.clone());
            let own = match (&parsed.foreign, &parsed.helm, &parsed.idl) {
                (Some(facts), _, _) => facts.definitions.len(),
                (None, Some(facts), _) => facts.definitions.len(),
                (None, None, Some(facts)) => facts.definitions.len(),
                (None, None, None) => parsed.syntax.symbols.len(),
            };
            match (
                definition,
                &mut parsed.foreign,
                &mut parsed.helm,
                &mut parsed.idl,
            ) {
                (Removed::Rust(symbol), None, None, None) if is_rust(file) => {
                    parsed.syntax.symbols.push(symbol.clone())
                }
                (Removed::Foreign(tag), Some(facts), _, _) => {
                    let handler = facts.definitions.len();
                    facts.definitions.push(tag.clone());
                    if facts.grammar.family() == Grammar::JavaScript
                        && tag.name == tag.path
                        && matches!(
                            tag.name.as_str(),
                            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
                        )
                        && let Some(route_path) = polyglot::nextjs_route_path(file)
                        && let Some(method) = HttpMethod::parse(&tag.name)
                    {
                        let route = polyglot::Route {
                            method: Some(method),
                            path: route_path,
                            handler,
                        };
                        if !facts.routes.contains(&route) {
                            facts.routes.push(route);
                        }
                    }
                }
                (Removed::Foreign(tag), None, Some(facts), _) => {
                    facts.definitions.push(tag.clone())
                }
                (Removed::Foreign(tag), None, None, Some(facts)) => {
                    facts.definitions.push(tag.clone())
                }
                _ => continue,
            }
            overlay
                .appended
                .entry(file.to_owned())
                .or_insert((own, Vec::new()))
                .1
                .push(entry);
        }
        let (mut index, ids) =
            Self::assemble(cache, manifests, configs, Refresh::default(), &overlay);
        let mut restored = vec![Vec::new(); removed.len()];
        for (entry, id) in ids {
            restored[entry].push(id);
        }
        // Keep the files parsed for this index, for `rust_paths_at`.
        index.source = Some(Box::new(Source::Loaded {
            cache: Cache {
                version: VERSION,
                files: overlay.files,
                skipped_binaries: BTreeMap::new(),
            },
            manifests: BTreeMap::new(),
            configs: ProjectConfigs::default(),
        }));
        Some((index, restored))
    }

    /// The paths the Rust parser recorded on `line` of `file`, with their
    /// kind, or `None` when this index did not parse `file` itself.
    pub fn rust_paths_at(&self, file: &str, line: usize) -> Option<Vec<(Kind, &[String])>> {
        let (cache, _, _) = self.source.as_ref()?.load()?;
        let parsed = cache.files.get(file)?;
        Some(
            parsed
                .syntax
                .references
                .iter()
                .filter(|reference| reference.line == line)
                .map(|reference| (reference.kind, reference.path.as_slice()))
                .collect(),
        )
    }

    /// Builds the index from parsed files, with `overlay` in place of the
    /// cached files it replaces. Returns each definition the overlay restored,
    /// as (removed entry, id).
    fn assemble(
        cache: &Cache,
        manifests: &BTreeMap<String, toml_edit::DocumentMut>,
        configs: &ProjectConfigs,
        refresh: Refresh,
        overlay: &Overlay,
    ) -> (Self, Vec<(usize, usize)>) {
        let mut restored = Vec::new();
        let targets = targets(&cache.files, manifests);
        let libraries = libraries(&targets);
        let units = source_units(&cache.files, &targets);
        let mut index = Self {
            definitions: Vec::new(),
            edges: Vec::new(),
            errors: cache
                .files
                .iter()
                .filter_map(|(file, parsed)| {
                    parsed
                        .error
                        .as_ref()
                        .map(|error| (file.clone(), error.clone()))
                })
                .collect(),
            files: cache
                .files
                .iter()
                .map(|(file, parsed)| (file.clone(), parsed.digest.clone()))
                .collect(),
            fingerprints: cache
                .files
                .iter()
                .map(|(file, parsed)| (file.clone(), parsed.fingerprint))
                .collect(),
            refresh,
            justless: "justless".into(),
            by_file: BTreeMap::new(),
            by_name: BTreeMap::new(),
            incoming: Vec::new(),
            outgoing: Vec::new(),
            external_trait_impls: BTreeMap::new(),
            source: None,
        };
        let parsed = |file: &str| overlay.parsed(cache, file);
        let mut precise = HashMap::<usize, HashMap<Vec<&str>, Vec<usize>>>::new();
        let mut origins = Vec::with_capacity(units.len());
        let mut owners = Vec::new();
        let mut def_namespace = Vec::new();
        let mut def_path = Vec::new();
        let mut def_module_len = Vec::new();
        for unit in &units {
            origins.push(index.definitions.len());
            for (position, symbol) in parsed(&unit.file).syntax.symbols.iter().enumerate() {
                let id = index.definitions.len();
                if let Some(entry) = overlay.restores(&unit.file, position) {
                    restored.push((entry, id));
                }
                owners.push(unit.target);
                def_namespace.push(unit.namespace());
                let mut path = Vec::with_capacity(unit.module.len() + symbol.path.len());
                path.extend(unit.module.iter().map(String::as_str));
                path.extend(symbol.path.iter().map(String::as_str));
                def_module_len.push(unit.module.len() + symbol.path.len().saturating_sub(1));
                def_path.push(path.clone());
                let prefix = unit
                    .target
                    .map(|target| targets[target].name.as_str())
                    .unwrap_or("crate");
                index.definitions.push(Definition {
                    qualified: display_path(&format!("{prefix}::{}", path.join("::"))).into_owned(),
                    kind: symbol.kind.clone(),
                    location: Location {
                        file: unit.file.clone(),
                        start: symbol.start,
                        end: symbol.end,
                    },
                    declaration: symbol.declaration,
                    test: symbol.test,
                });
                index.by_file.entry(unit.file.clone()).or_default().push(id);
                index
                    .by_name
                    .entry(symbol.name.clone())
                    .or_default()
                    .push(id);
                precise
                    .entry(unit.namespace())
                    .or_default()
                    .entry(path)
                    .or_default()
                    .push(id);
            }
        }

        let mut def_returns: Vec<Option<&TypeRef>> = vec![None; index.definitions.len()];
        let mut def_passthroughs: Vec<Option<&GenericPassthrough>> =
            vec![None; index.definitions.len()];
        let mut struct_fields: HashMap<usize, HashMap<&str, &TypeRef>> = HashMap::new();
        for (unit, &origin) in units.iter().zip(&origins) {
            let syntax = &parsed(&unit.file).syntax;
            for entry in &syntax.symbol_types {
                if let Some(symbol) = syntax.symbols.get(entry.symbol)
                    && entry.module_len <= symbol.path.len()
                {
                    let id = origin + entry.symbol;
                    def_returns[id] = Some(&entry.ty);
                    def_module_len[id] = unit.module.len() + entry.module_len;
                }
            }
            for passthrough in &syntax.passthroughs {
                if passthrough.symbol < syntax.symbols.len() {
                    def_passthroughs[origin + passthrough.symbol] = Some(passthrough);
                }
            }
            for field in &syntax.fields {
                if field.owner < syntax.symbols.len() {
                    struct_fields
                        .entry(origin + field.owner)
                        .or_default()
                        .insert(field.name.as_str(), &field.ty);
                }
            }
        }

        let mut imports = HashMap::<usize, HashMap<Vec<&str>, Vec<Binding<'_>>>>::new();
        for (unit, origin) in units.iter().zip(&origins) {
            for import in &parsed(&unit.file).syntax.imports {
                let mut module = Vec::with_capacity(unit.module.len() + import.module.len());
                module.extend(unit.module.iter().map(String::as_str));
                module.extend(import.module.iter().map(String::as_str));
                imports
                    .entry(unit.namespace())
                    .or_default()
                    .entry(module)
                    .or_default()
                    .push(Binding {
                        from: import
                            .from
                            .map(|id| origin + id)
                            .filter(|id| index.definitions[*id].kind != "module"),
                        import,
                    });
            }
        }
        let mut resolver = Resolver {
            aliases: imports
                .values()
                .flat_map(HashMap::values)
                .flatten()
                .filter_map(|binding| binding.import.alias.as_deref())
                .collect(),
            precise,
            imports,
            libraries,
            reach: reachable_packages(&targets),
            owners,
            def_namespace,
            def_path,
            def_module_len,
            def_returns,
            def_passthroughs,
            struct_fields,
            trait_supertraits: HashMap::new(),
            type_traits: HashMap::new(),
            targets: &targets,
            definitions: &index.definitions,
            by_name: index
                .by_name
                .iter()
                .map(|(name, ids)| (name.as_str(), ids.as_slice()))
                .collect(),
        };
        let has_idl = cache.files.keys().any(|file| parsed(file).idl.is_some());
        let mut unresolved_rust = Vec::<(Option<usize>, &str, &Reference)>::new();
        let mut seen = HashSet::new();
        let mut resolved = Vec::new();
        let mut unit_module = Vec::new();
        let mut ref_path = Vec::new();
        let mut ref_module = Vec::new();
        for (unit, &origin) in units.iter().zip(&origins) {
            let syntax = &parsed(&unit.file).syntax;
            for st in &syntax.trait_supertraits {
                if st.trait_symbol >= syntax.symbols.len() {
                    continue;
                }
                let trait_id = origin + st.trait_symbol;
                let slices: Vec<&str> = st.supertrait_path.iter().map(String::as_str).collect();
                if let Some(ids) = resolver.resolve_path(
                    unit.namespace(),
                    resolver.def_module(trait_id),
                    None,
                    &slices,
                    IMPORT_HOPS,
                    0,
                ) {
                    let supers: Vec<usize> = ids
                        .iter()
                        .copied()
                        .filter(|&id| id != trait_id && index.definitions[id].kind == "trait")
                        .collect();
                    if !supers.is_empty() {
                        let entry = resolver.trait_supertraits.entry(trait_id).or_default();
                        for sid in supers {
                            if !entry.contains(&sid) {
                                entry.push(sid);
                            }
                        }
                    }
                }
            }
        }
        for (unit, &origin) in units.iter().zip(&origins) {
            unit_module.clear();
            unit_module.extend(unit.module.iter().map(String::as_str));
            let syntax = &parsed(&unit.file).syntax;
            for ti in &syntax.trait_impls {
                let full_module = if ti.module.is_empty() {
                    unit_module.as_slice()
                } else {
                    ref_module.clear();
                    ref_module.extend_from_slice(&unit_module);
                    ref_module.extend(ti.module.iter().map(String::as_str));
                    ref_module.as_slice()
                };
                let from_id = ti
                    .from
                    .filter(|&id| id < syntax.symbols.len())
                    .map(|id| origin + id);
                let trait_slices: Vec<&str> = ti.trait_path.iter().map(String::as_str).collect();
                let trait_ids: Vec<usize> = resolver
                    .resolve_path(
                        unit.namespace(),
                        full_module,
                        from_id,
                        &trait_slices,
                        IMPORT_HOPS,
                        0,
                    )
                    .map(|ids| {
                        ids.iter()
                            .copied()
                            .filter(|&id| index.definitions[id].kind == "trait")
                            .collect()
                    })
                    .unwrap_or_default();
                let target_type_id = (!ti.target_path.is_empty())
                    .then(|| {
                        let target_slices: Vec<&str> =
                            ti.target_path.iter().map(String::as_str).collect();
                        let [raw_id] = resolver.resolve_path(
                            unit.namespace(),
                            full_module,
                            from_id,
                            &target_slices,
                            IMPORT_HOPS,
                            0,
                        )?
                        else {
                            return None;
                        };
                        match resolver.peel_aliases(EvalType::workspace(*raw_id)) {
                            EvalType::Workspace {
                                def_id,
                                wrappers,
                                is_async: false,
                                ..
                            } if wrappers.is_empty()
                                && matches!(
                                    index.definitions[def_id].kind.as_str(),
                                    "struct" | "enum" | "union"
                                ) =>
                            {
                                Some(def_id)
                            }
                            _ => None,
                        }
                    })
                    .flatten();
                if !trait_ids.is_empty() {
                    if let Some(target_id) = target_type_id {
                        let entry = resolver.type_traits.entry(target_id).or_default();
                        for &tid in &trait_ids {
                            if !entry.contains(&tid) {
                                entry.push(tid);
                            }
                        }
                    }
                    for &method_sym in &ti.methods {
                        if method_sym >= syntax.symbols.len() {
                            continue;
                        }
                        let impl_method_id = origin + method_sym;
                        let method_name = syntax.symbols[method_sym].name.as_str();
                        let decl_line = index.definitions[impl_method_id].declaration;
                        for &tid in &trait_ids {
                            if let Some(trait_method_ids) =
                                resolver.lookup_method_on_def(tid, method_name)
                            {
                                for &trait_method_id in trait_method_ids {
                                    if trait_method_id != impl_method_id
                                        && seen.insert((
                                            Some(trait_method_id),
                                            impl_method_id,
                                            unit.file.as_str(),
                                            decl_line,
                                            Kind::Method as u8,
                                        ))
                                    {
                                        index.edges.push(Edge {
                                            from: Some(trait_method_id),
                                            to: impl_method_id,
                                            kind: Kind::Method,
                                            inferred: true,
                                            location: Location {
                                                file: unit.file.clone(),
                                                start: decl_line,
                                                end: decl_line,
                                            },
                                        });
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(target_id) = target_type_id {
                    for &method_sym in &ti.methods {
                        if method_sym < syntax.symbols.len() {
                            index
                                .external_trait_impls
                                .insert(origin + method_sym, target_id);
                        }
                    }
                }
            }
        }
        let mut rust_data_refs: Vec<(Option<usize>, &str, usize, String)> = Vec::new();
        for (unit, origin) in units.iter().zip(&origins) {
            unit_module.clear();
            unit_module.extend(unit.module.iter().map(String::as_str));
            let syntax = &parsed(&unit.file).syntax;
            let mut receiver_cursor = 0usize;
            for (ref_idx, reference) in syntax.references.iter().enumerate() {
                while receiver_cursor < syntax.receivers.len()
                    && syntax.receivers[receiver_cursor].reference < ref_idx
                {
                    receiver_cursor += 1;
                }
                let receiver = syntax
                    .receivers
                    .get(receiver_cursor)
                    .filter(|chain| chain.reference == ref_idx);
                let from = reference.from.map(|id| origin + id);
                if reference.kind == Kind::Data {
                    if !reference.path.is_empty() {
                        let table = if reference.path.len() == 1 {
                            reference.path[0].to_ascii_lowercase()
                        } else {
                            reference.path.join(".").to_ascii_lowercase()
                        };
                        rust_data_refs.push((from, unit.file.as_str(), reference.line, table));
                    }
                    continue;
                }
                resolver.resolve(
                    unit,
                    &unit_module,
                    from,
                    reference,
                    receiver,
                    &mut ref_path,
                    &mut ref_module,
                    &mut resolved,
                );
                if resolved.is_empty() && has_idl && !reference.inferred_receiver {
                    unresolved_rust.push((from, unit.file.as_str(), reference));
                }
                for &(to, kind, inferred) in &resolved {
                    if seen.insert((from, to, unit.file.as_str(), reference.line, kind as u8)) {
                        index.edges.push(Edge {
                            from,
                            to,
                            kind,
                            inferred,
                            location: Location {
                                file: unit.file.clone(),
                                start: reference.line,
                                end: reference.line,
                            },
                        });
                    }
                }
            }
        }
        let mut rust_routes: Vec<(Option<HttpMethod>, String, usize)> = Vec::new();
        for (unit, &origin) in units.iter().zip(&origins) {
            unit_module.clear();
            unit_module.extend(unit.module.iter().map(String::as_str));
            let syntax = &parsed(&unit.file).syntax;
            for route in &syntax.routes {
                match &route.handler {
                    RouteHandler::Symbol(sym) => {
                        if *sym < syntax.symbols.len() {
                            rust_routes.push((route.method, route.path.clone(), origin + *sym));
                        }
                    }
                    RouteHandler::Path { module, from, path } => {
                        let full_module = if module.is_empty() {
                            unit_module.as_slice()
                        } else {
                            ref_module.clear();
                            ref_module.extend_from_slice(&unit_module);
                            ref_module.extend(module.iter().map(String::as_str));
                            ref_module.as_slice()
                        };
                        let from_id = from
                            .filter(|&id| id < syntax.symbols.len())
                            .map(|id| origin + id);
                        let slices: Vec<&str> = path.iter().map(String::as_str).collect();
                        if let Some(ids) =
                            resolver.lookup_value_path(unit, full_module, from_id, &slices)
                        {
                            for &id in ids {
                                rust_routes.push((route.method, route.path.clone(), id));
                            }
                        }
                    }
                }
            }
        }
        let rust_def_count = index.definitions.len();
        let idl_symbols = index.add_idl(cache, overlay, &mut restored);
        if !unresolved_rust.is_empty() && !idl_symbols.is_empty() {
            for (from, file, reference) in unresolved_rust {
                let target = if reference.path.len() >= 2 {
                    let owner = reference.path[reference.path.len() - 2].as_str();
                    let last = reference.path[reference.path.len() - 1].as_str();
                    idl_symbols
                        .resolve_member(owner, last)
                        .or_else(|| idl_symbols.resolve_type(last))
                        .or_else(|| idl_symbols.resolve_operation(last))
                } else {
                    reference.path.last().and_then(|last| {
                        idl_symbols
                            .resolve_type(last)
                            .or_else(|| idl_symbols.resolve_operation(last))
                            .or_else(|| {
                                (reference.kind == Kind::Reference)
                                    .then(|| idl_symbols.resolve_channel(last))
                                    .flatten()
                            })
                    })
                };
                if let Some((to, inferred)) = target {
                    let kind = if reference.kind == Kind::Import {
                        Kind::Reference
                    } else {
                        reference.kind
                    };
                    if seen.insert((from, to, file, reference.line, kind as u8)) {
                        index.edges.push(Edge {
                            from,
                            to,
                            kind,
                            inferred,
                            location: Location {
                                file: file.to_owned(),
                                start: reference.line,
                                end: reference.line,
                            },
                        });
                    }
                }
            }
        }
        if idl_symbols.has_openapi() || idl_symbols.has_idl_routes() || idl_symbols.has_asyncapi() {
            let mut rust_route_linked = HashSet::<(usize, usize)>::new();
            let mut rust_api_seen = HashSet::<(usize, usize, u8, usize)>::new();
            if idl_symbols.has_idl_routes() {
                for &(method, ref path, handler_id) in &rust_routes {
                    for ep_id in idl_symbols
                        .resolve_idl_routes(method, path)
                        .into_iter()
                        .flatten()
                    {
                        let hdef = &index.definitions[handler_id];
                        let file = hdef.location.file.clone();
                        let line = hdef.declaration;
                        Self::push_unique_edge(
                            &mut index.edges,
                            &mut rust_api_seen,
                            &file,
                            handler_id,
                            ep_id,
                            Kind::Route,
                            line,
                            true,
                        );
                        rust_route_linked.insert((handler_id, ep_id));
                    }
                }
            }
            if rust_def_count > 0 {
                let mut rust_types = BTreeMap::<String, Vec<usize>>::new();
                let mut rust_types_compact = BTreeMap::<String, Vec<usize>>::new();
                let mut rust_fns = BTreeMap::<String, Vec<usize>>::new();
                let mut rust_fns_compact = BTreeMap::<String, Vec<usize>>::new();
                let mut rust_consts_compact = BTreeMap::<String, Vec<usize>>::new();
                for id in 0..rust_def_count {
                    let def = &index.definitions[id];
                    if def.test || looks_like_test_file(&def.location.file) {
                        continue;
                    }
                    let short = def.qualified.rsplit("::").next().unwrap_or(&def.qualified);
                    if matches!(def.kind.as_str(), "struct" | "enum" | "type" | "trait") {
                        rust_types.entry(short.to_owned()).or_default().push(id);
                        if idl_symbols.has_asyncapi() {
                            rust_types_compact
                                .entry(compact_ident_ascii(short))
                                .or_default()
                                .push(id);
                        }
                    } else if matches!(def.kind.as_str(), "function" | "method") {
                        rust_fns.entry(short.to_owned()).or_default().push(id);
                        rust_fns_compact
                            .entry(compact_ident_ascii(short))
                            .or_default()
                            .push(id);
                    } else if idl_symbols.has_asyncapi()
                        && matches!(def.kind.as_str(), "constant" | "static")
                    {
                        rust_consts_compact
                            .entry(compact_ident_ascii(short))
                            .or_default()
                            .push(id);
                    }
                }
                for (&schema_name, ids) in &idl_symbols.openapi_schemas {
                    let Some(schema_id) = unique(ids.iter().copied()) else {
                        continue;
                    };
                    if is_generic_openapi_schema_name(schema_name) {
                        continue;
                    }
                    if let Some(rust_id) = only(rust_types.get(schema_name)) {
                        let def = &index.definitions[rust_id];
                        let file = def.location.file.clone();
                        let line = def.declaration;
                        Self::push_unique_edge(
                            &mut index.edges,
                            &mut rust_api_seen,
                            &file,
                            rust_id,
                            schema_id,
                            Kind::Reference,
                            line,
                            true,
                        );
                    }
                }
                for (&op_name, ids) in &idl_symbols.openapi_ops {
                    let Some(ep_id) = unique(ids.iter().copied()) else {
                        continue;
                    };
                    if is_generic_openapi_op_name(op_name) {
                        continue;
                    }
                    let compact = compact_ident_ascii(op_name);
                    let matched = only(rust_fns.get(op_name)).or_else(|| {
                        (compact.len() >= 5)
                            .then(|| only(rust_fns_compact.get(&compact)))
                            .flatten()
                    });
                    if let Some(rust_id) = matched
                        && !rust_route_linked.contains(&(rust_id, ep_id))
                    {
                        let def = &index.definitions[rust_id];
                        let file = def.location.file.clone();
                        let line = def.declaration;
                        Self::push_unique_edge(
                            &mut index.edges,
                            &mut rust_api_seen,
                            &file,
                            rust_id,
                            ep_id,
                            Kind::Reference,
                            line,
                            true,
                        );
                    }
                }
                if idl_symbols.has_asyncapi() {
                    for (&schema_name, ids) in &idl_symbols.asyncapi_schemas {
                        let Some(schema_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_schema_name(schema_name) {
                            continue;
                        }
                        if let Some(rust_id) = only(rust_types.get(schema_name)) {
                            let def = &index.definitions[rust_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut index.edges,
                                &mut rust_api_seen,
                                &file,
                                rust_id,
                                schema_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (&msg_name, ids) in &idl_symbols.asyncapi_messages {
                        if idl_symbols.asyncapi_schemas.contains_key(msg_name) {
                            continue;
                        }
                        let Some(msg_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_schema_name(msg_name) {
                            continue;
                        }
                        if let Some(rust_id) = only(rust_types.get(msg_name)) {
                            let def = &index.definitions[rust_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut index.edges,
                                &mut rust_api_seen,
                                &file,
                                rust_id,
                                msg_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (&op_name, ids) in &idl_symbols.asyncapi_ops {
                        let Some(op_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_asyncapi_op_name(op_name) {
                            continue;
                        }
                        let compact = compact_ident_ascii(op_name);
                        let matched = only(rust_fns.get(op_name)).or_else(|| {
                            (compact.len() >= 5)
                                .then(|| only(rust_fns_compact.get(&compact)))
                                .flatten()
                        });
                        if let Some(rust_id) = matched {
                            let def = &index.definitions[rust_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut index.edges,
                                &mut rust_api_seen,
                                &file,
                                rust_id,
                                op_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (compact_ch, ids) in &idl_symbols.asyncapi_channels_compact {
                        let Some(ch_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        let matched = only(rust_consts_compact.get(compact_ch))
                            .or_else(|| only(rust_fns_compact.get(compact_ch)))
                            .or_else(|| only(rust_types_compact.get(compact_ch)));
                        if let Some(rust_id) = matched {
                            let def = &index.definitions[rust_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut index.edges,
                                &mut rust_api_seen,
                                &file,
                                rust_id,
                                ch_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                }
            }
        }
        index.add_foreign(
            cache,
            overlay,
            configs,
            &rust_routes,
            &rust_data_refs,
            &idl_symbols,
            &mut restored,
        );
        index.add_helm(cache, overlay, &mut restored);
        index.incoming = vec![Vec::new(); index.definitions.len()];
        index.outgoing = vec![Vec::new(); index.definitions.len()];
        for (id, edge) in index.edges.iter().enumerate() {
            index.incoming[edge.to].push(id);
            if let Some(from) = edge.from {
                index.outgoing[from].push(id);
            }
        }
        (index, restored)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_foreign(
        &mut self,
        cache: &Cache,
        overlay: &Overlay,
        configs: &ProjectConfigs,
        rust_routes: &[(Option<HttpMethod>, String, usize)],
        rust_data_refs: &[(Option<usize>, &str, usize, String)],
        idl_symbols: &IdlSymbols<'_>,
        restored: &mut Vec<(usize, usize)>,
    ) {
        let mut units = BTreeMap::new();
        let mut routes_by_method = BTreeMap::<(Option<HttpMethod>, String), Vec<usize>>::new();
        let mut routes_by_path = BTreeMap::<String, Vec<usize>>::new();
        let mut tables_exact = BTreeMap::<&str, Vec<usize>>::new();
        let mut tables = BTreeMap::<&str, Vec<usize>>::new();
        let mut tables_lower = BTreeMap::<String, Vec<usize>>::new();
        let mut sql_tables_compact = BTreeMap::<String, Vec<usize>>::new();
        let mut sql_callables_exact = BTreeMap::<&str, Vec<usize>>::new();
        let mut sql_callables = BTreeMap::<&str, Vec<usize>>::new();
        let mut sql_types_exact = BTreeMap::<&str, Vec<usize>>::new();
        let mut sql_types = BTreeMap::<&str, Vec<usize>>::new();
        let mut families = BTreeMap::<(Grammar, &str), Vec<usize>>::new();
        let mut hcl_by_dir = BTreeMap::<(Cow<'_, str>, &str), Vec<usize>>::new();
        let mut go_by_dir = BTreeMap::<(String, &str), Vec<usize>>::new();
        let mut go_methods_by_dir = BTreeMap::<(String, String), Vec<usize>>::new();
        let mut go_methods_by_name_in_dir = BTreeMap::<(String, &str), Vec<usize>>::new();
        let mut go_pkg_files = BTreeMap::<String, Vec<&str>>::new();
        let mut units_by_family = BTreeMap::<Grammar, Vec<&str>>::new();
        // Definitions by file and path, for a member a reference qualifies by
        // its type, and the TypeScript interface and type alias members that
        // only such a reference links to.
        let mut by_path = HashMap::<(&str, &str), Vec<usize>>::new();
        let mut signatures = HashSet::<usize>::new();
        let mut foreign_route_handlers: Vec<(&str, Option<HttpMethod>, String, usize)> = Vec::new();
        let mut foreign_oa_types = BTreeMap::<(Grammar, &str), Vec<usize>>::new();
        let mut foreign_api_types_compact = BTreeMap::<(Grammar, String), Vec<usize>>::new();
        let mut foreign_oa_callables = BTreeMap::<(Grammar, &str), Vec<usize>>::new();
        let mut foreign_oa_callables_compact = BTreeMap::<(Grammar, String), Vec<usize>>::new();
        let mut foreign_api_consts_compact = BTreeMap::<(Grammar, String), Vec<usize>>::new();
        let has_openapi = idl_symbols.has_openapi();
        let has_idl_routes = idl_symbols.has_idl_routes();
        let has_asyncapi = idl_symbols.has_asyncapi();

        let register_route =
            |by_name: &mut BTreeMap<String, Vec<usize>>,
             by_method: &mut BTreeMap<(Option<HttpMethod>, String), Vec<usize>>,
             by_path_map: &mut BTreeMap<String, Vec<usize>>,
             method: Option<HttpMethod>,
             path: String,
             id: usize| {
                let entry = by_method.entry((method, path.clone())).or_default();
                if !entry.contains(&id) {
                    entry.push(id);
                }
                let p_entry = by_path_map.entry(path.clone()).or_default();
                if !p_entry.contains(&id) {
                    p_entry.push(id);
                }
                let n_entry = by_name.entry(path).or_default();
                if !n_entry.contains(&id) {
                    n_entry.push(id);
                }
            };

        for (method, path, id) in rust_routes {
            register_route(
                &mut self.by_name,
                &mut routes_by_method,
                &mut routes_by_path,
                *method,
                path.clone(),
                *id,
            );
        }

        for file in cache.files.keys() {
            let Some(facts) = &overlay.parsed(cache, file).foreign else {
                continue;
            };
            let module = self.add_file_definition(file, facts.lines);
            let origin = self.definitions.len();
            let family = facts.grammar.family();
            let hcl_dir = (family == Grammar::Hcl).then(|| parent_dir_key(file));
            let go_dir = (family == Grammar::Go).then(|| parent_dir_key(file).into_owned());
            if let Some(ref dir) = go_dir
                && !file.ends_with("_test.go")
            {
                go_pkg_files.entry(dir.clone()).or_default().push(file);
            }
            units.insert(file.as_str(), (module, origin, facts));
            units_by_family.entry(family).or_default().push(file);
            let signature_owners: HashSet<&str> = if family == Grammar::JavaScript {
                facts
                    .definitions
                    .iter()
                    .filter(|definition| matches!(definition.kind.as_str(), "interface" | "type"))
                    .map(|definition| definition.path.as_str())
                    .collect()
            } else {
                HashSet::new()
            };
            for (position, tag) in facts.definitions.iter().enumerate() {
                if let Some(entry) = overlay.restores(file, position) {
                    restored.push((entry, self.definitions.len()));
                }
                let id = self.add_polyglot_definition(file, tag);
                families.entry((family, &tag.name)).or_default().push(id);
                by_path
                    .entry((file.as_str(), tag.path.as_str()))
                    .or_default()
                    .push(id);
                if let Some((owner, _)) = tag.path.rsplit_once("::")
                    && signature_owners.contains(owner)
                {
                    signatures.insert(id);
                }
                // A C# type nested in another is named `Outer.Inner`, and a
                // query may still name it `Inner`, as it did before.
                if facts.grammar == Grammar::CSharp
                    && polyglot::CSHARP_NESTED_TYPES.contains(&tag.kind.as_str())
                    && let Some((_, short)) = tag.name.rsplit_once('.')
                {
                    self.by_name.entry(short.to_owned()).or_default().push(id);
                }
                if let Some(ref dir) = hcl_dir {
                    hcl_by_dir
                        .entry((dir.clone(), &tag.name))
                        .or_default()
                        .push(id);
                }
                if let Some(ref dir) = go_dir {
                    if tag.name == tag.path {
                        go_by_dir
                            .entry((dir.clone(), tag.name.as_str()))
                            .or_default()
                            .push(id);
                    } else if tag.path.contains("::") {
                        go_methods_by_dir
                            .entry((dir.clone(), tag.path.clone()))
                            .or_default()
                            .push(id);
                        go_methods_by_name_in_dir
                            .entry((dir.clone(), tag.name.as_str()))
                            .or_default()
                            .push(id);
                    }
                }
                if (has_openapi || has_asyncapi)
                    && !matches!(family, Grammar::Sql | Grammar::Hcl)
                    && !tag.test
                    && !looks_like_test_file(file)
                {
                    if matches!(
                        tag.kind.as_str(),
                        "class" | "interface" | "type" | "struct" | "enum" | "record" | "model"
                    ) {
                        foreign_oa_types
                            .entry((family, tag.name.as_str()))
                            .or_default()
                            .push(id);
                        if has_asyncapi {
                            foreign_api_types_compact
                                .entry((family, compact_ident_ascii(&tag.name)))
                                .or_default()
                                .push(id);
                        }
                    } else if matches!(tag.kind.as_str(), "function" | "method") {
                        foreign_oa_callables
                            .entry((family, tag.name.as_str()))
                            .or_default()
                            .push(id);
                        foreign_oa_callables_compact
                            .entry((family, compact_ident_ascii(&tag.name)))
                            .or_default()
                            .push(id);
                    } else if has_asyncapi
                        && matches!(tag.kind.as_str(), "constant" | "static" | "variable")
                    {
                        foreign_api_consts_compact
                            .entry((family, compact_ident_ascii(&tag.name)))
                            .or_default()
                            .push(id);
                    }
                }
                if matches!(tag.kind.as_str(), "table" | "view") {
                    let push_unique =
                        |map: &mut BTreeMap<String, Vec<usize>>, key: String, id: usize| {
                            let entry = map.entry(key).or_default();
                            if !entry.contains(&id) {
                                entry.push(id);
                            }
                        };
                    tables_exact.entry(&tag.name).or_default().push(id);
                    tables.entry(&tag.name).or_default().push(id);
                    push_unique(&mut tables_lower, tag.name.to_ascii_lowercase(), id);
                    if facts.grammar == Grammar::Sql {
                        sql_types_exact.entry(&tag.name).or_default().push(id);
                        sql_types.entry(&tag.name).or_default().push(id);
                        let short = tag
                            .name
                            .rsplit_once('.')
                            .map_or(tag.name.as_str(), |(_, s)| s);
                        let compact = compact_ident_ascii(short);
                        if !compact.is_empty() {
                            push_unique(&mut sql_tables_compact, compact.clone(), id);
                            for singular in singular_compact_variants(&compact) {
                                push_unique(&mut sql_tables_compact, singular, id);
                            }
                        }
                    }
                    if let Some((_, short)) = tag.name.rsplit_once('.') {
                        tables.entry(short).or_default().push(id);
                        push_unique(&mut tables_lower, short.to_ascii_lowercase(), id);
                        if facts.grammar == Grammar::Sql {
                            sql_types.entry(short).or_default().push(id);
                        }
                        // Queries may name a schema-qualified table by its short name.
                        self.by_name.entry(short.to_owned()).or_default().push(id);
                    }
                } else if facts.grammar == Grammar::Sql {
                    if matches!(tag.kind.as_str(), "function" | "procedure") {
                        sql_callables_exact.entry(&tag.name).or_default().push(id);
                        sql_callables.entry(&tag.name).or_default().push(id);
                        if let Some((_, short)) = tag.name.rsplit_once('.') {
                            sql_callables.entry(short).or_default().push(id);
                            self.by_name.entry(short.to_owned()).or_default().push(id);
                        }
                    } else if matches!(tag.kind.as_str(), "enum" | "type") {
                        sql_types_exact.entry(&tag.name).or_default().push(id);
                        sql_types.entry(&tag.name).or_default().push(id);
                        if let Some((_, short)) = tag.name.rsplit_once('.') {
                            sql_types.entry(short).or_default().push(id);
                            self.by_name.entry(short.to_owned()).or_default().push(id);
                        }
                    } else if tag.kind == "trigger"
                        && let Some((_, short)) = tag.name.rsplit_once('.')
                    {
                        self.by_name.entry(short.to_owned()).or_default().push(id);
                    }
                }
            }
            for route in &facts.routes {
                if route.handler >= facts.definitions.len() {
                    continue;
                }
                let id = origin + route.handler;
                register_route(
                    &mut self.by_name,
                    &mut routes_by_method,
                    &mut routes_by_path,
                    route.method,
                    route.path.clone(),
                    id,
                );
                if has_idl_routes {
                    foreign_route_handlers.push((
                        file.as_str(),
                        route.method,
                        route.path.clone(),
                        id,
                    ));
                }
            }
        }

        let resolve_non_sql_data = |name: &str| -> Option<(usize, bool)> {
            let lower = name.to_ascii_lowercase();
            let short_lower = lower.rsplit_once('.').map_or(lower.as_str(), |(_, s)| s);
            only(tables_exact.get(name))
                .or_else(|| only(tables.get(name)))
                .or_else(|| {
                    name.rsplit_once('.')
                        .and_then(|(_, short)| only(tables.get(short)))
                })
                .or_else(|| only(tables_lower.get(&lower)))
                .or_else(|| only(tables_lower.get(short_lower)))
                .map(|id| (id, true))
                .or_else(|| idl_symbols.resolve_prisma_table(name))
        };

        if !rust_data_refs.is_empty() {
            let mut rust_data_seen = HashSet::<(Option<usize>, usize, &str, usize)>::new();
            for &(from, file, line, ref table) in rust_data_refs {
                if let Some((to, inferred)) = resolve_non_sql_data(table)
                    && from != Some(to)
                    && rust_data_seen.insert((from, to, file, line))
                {
                    self.edges.push(Edge {
                        from,
                        to,
                        kind: Kind::Data,
                        inferred,
                        location: Location {
                            file: file.to_owned(),
                            start: line,
                            end: line,
                        },
                    });
                }
            }
        }

        if (!tables.is_empty() || !sql_tables_compact.is_empty())
            && (!idl_symbols.prisma_mapped_tables.is_empty()
                || !idl_symbols.prisma_models.is_empty())
        {
            let mut prisma_sql_seen = HashSet::<(usize, usize, u8, usize)>::new();
            let mut prisma_mapped_models = HashSet::<usize>::new();
            for &(prisma_id, table_name, file, line) in &idl_symbols.prisma_mapped_tables {
                prisma_mapped_models.insert(prisma_id);
                let lower = table_name.to_ascii_lowercase();
                let short = table_name.rsplit_once('.').map_or(table_name, |(_, s)| s);
                let short_lower = short.to_ascii_lowercase();
                let compact = compact_ident_ascii(short);
                let sql_target = only(tables_exact.get(table_name))
                    .map(|id| (id, false))
                    .or_else(|| only(tables_exact.get(lower.as_str())).map(|id| (id, false)))
                    .or_else(|| only(tables.get(table_name)).map(|id| (id, true)))
                    .or_else(|| {
                        table_name
                            .rsplit_once('.')
                            .and_then(|(_, s)| only(tables.get(s)))
                            .map(|id| (id, true))
                    })
                    .or_else(|| only(tables_lower.get(&lower)).map(|id| (id, true)))
                    .or_else(|| only(tables_lower.get(&short_lower)).map(|id| (id, true)))
                    .or_else(|| only(sql_tables_compact.get(&compact)).map(|id| (id, true)));
                if let Some((sql_id, inferred)) = sql_target {
                    Self::push_unique_edge(
                        &mut self.edges,
                        &mut prisma_sql_seen,
                        file,
                        prisma_id,
                        sql_id,
                        Kind::Data,
                        line,
                        inferred,
                    );
                }
            }
            if !sql_tables_compact.is_empty() {
                for &prisma_id in &idl_symbols.prisma_models {
                    if prisma_mapped_models.contains(&prisma_id) {
                        continue;
                    }
                    let def = &self.definitions[prisma_id];
                    let short = def.qualified.rsplit("::").next().unwrap_or(&def.qualified);
                    let lower = short.to_ascii_lowercase();
                    let compact = compact_ident_ascii(short);
                    let sql_target = only(tables_exact.get(lower.as_str()))
                        .or_else(|| only(tables.get(lower.as_str())))
                        .or_else(|| only(tables_lower.get(&lower)))
                        .or_else(|| only(sql_tables_compact.get(&compact)))
                        .or_else(|| {
                            let mut hits = Vec::new();
                            for variant in singular_compact_variants(&compact) {
                                if let Some(ids) = sql_tables_compact.get(&variant) {
                                    hits.extend(ids.iter().copied());
                                }
                            }
                            unique(hits.into_iter())
                        });
                    if let Some(sql_id) = sql_target {
                        let file = def.location.file.clone();
                        let line = def.declaration;
                        Self::push_unique_edge(
                            &mut self.edges,
                            &mut prisma_sql_seen,
                            &file,
                            prisma_id,
                            sql_id,
                            Kind::Data,
                            line,
                            true,
                        );
                    }
                }
            }
        }

        let mut oa_route_linked = HashSet::<(usize, usize)>::new();
        if has_idl_routes && !foreign_route_handlers.is_empty() {
            let mut oa_seen = HashSet::<(usize, usize, u8, usize)>::new();
            for (file, method, path, handler_id) in &foreign_route_handlers {
                for ep_id in idl_symbols
                    .resolve_idl_routes(*method, path)
                    .into_iter()
                    .flatten()
                {
                    let line = self.definitions[*handler_id].declaration;
                    Self::push_unique_edge(
                        &mut self.edges,
                        &mut oa_seen,
                        file,
                        *handler_id,
                        ep_id,
                        Kind::Route,
                        line,
                        true,
                    );
                    oa_route_linked.insert((*handler_id, ep_id));
                }
            }
        }

        let mut seen = HashSet::new();
        let mut c_cpp_includes = HashMap::<&str, Vec<&str>>::new();
        for (&file, &(module, origin, facts)) in &units {
            let family = facts.grammar.family();
            let mut aliases = BTreeMap::<&str, Vec<usize>>::new();
            let mut wildcard_files = Vec::<&str>::new();
            let mut ns_files = HashMap::<&str, Vec<&str>>::new();
            let mut external_ns = HashSet::<&str>::new();
            let mut locals = HashMap::<&str, Option<usize>>::new();
            for (id, tag) in facts.definitions.iter().enumerate() {
                if tag.name == tag.path {
                    locals
                        .entry(tag.name.as_str())
                        .and_modify(|slot| *slot = None)
                        .or_insert(Some(origin + id));
                }
            }
            let mut attach = |from, to, kind, line, inferred| {
                Self::push_unique_edge(
                    &mut self.edges,
                    &mut seen,
                    file,
                    from,
                    to,
                    kind,
                    line,
                    inferred,
                );
            };
            for import in &facts.imports {
                if family == Grammar::Go {
                    if let Some(pkg_files) =
                        go_import_package_files(file, &import.path, configs, &go_pkg_files)
                    {
                        for &target in &pkg_files {
                            let &(target_module, _, _) = &units[target];
                            attach(module, target_module, Kind::Import, import.line, false);
                        }
                        if let Some(ns) = import.namespace.as_deref() {
                            ns_files.insert(ns, pkg_files.clone());
                        }
                        if import.wildcard {
                            wildcard_files.extend(pkg_files);
                        }
                    } else if let Some(ns) = import.namespace.as_deref() {
                        external_ns.insert(ns);
                    }
                    continue;
                }
                let target = import_target(
                    file,
                    family,
                    &import.path,
                    configs,
                    &units,
                    &units_by_family,
                );
                let Some(target) = target else {
                    if family == Grammar::Python {
                        for (alias, name) in &import.bindings {
                            if let Some(sub_file) = python_submodule_target(
                                file,
                                &import.path,
                                name,
                                configs,
                                &units,
                                &units_by_family,
                            ) {
                                let &(sub_mod, _, _) = &units[sub_file];
                                attach(module, sub_mod, Kind::Import, import.line, false);
                                ns_files.entry(alias.as_str()).or_default().push(sub_file);
                            }
                        }
                    }
                    if !import.reexport
                        && let Some(ns) = import.namespace.as_deref()
                    {
                        external_ns.insert(ns);
                    }
                    continue;
                };
                let &(target_module, _, target_facts) = &units[target];
                attach(module, target_module, Kind::Import, import.line, false);
                if matches!(facts.grammar, Grammar::C | Grammar::Cpp)
                    && matches!(target_facts.grammar, Grammar::C | Grammar::Cpp)
                    && is_c_cpp_header(target)
                {
                    let inc = c_cpp_includes.entry(file).or_default();
                    if !inc.contains(&target) {
                        inc.push(target);
                    }
                }
                if !import.reexport
                    && let Some(ns) = import.namespace.as_deref()
                {
                    ns_files.entry(ns).or_default().push(target);
                }
                if !import.reexport && import.wildcard {
                    wildcard_files.push(target);
                }
                for (alias, name) in &import.bindings {
                    let mut found = Vec::new();
                    resolve_foreign_export(
                        target,
                        name,
                        FOREIGN_REEXPORT_HOPS,
                        &mut HashSet::new(),
                        configs,
                        &units,
                        &units_by_family,
                        &mut found,
                    );
                    if !found.is_empty() {
                        found.sort_unstable();
                        found.dedup();
                        for id in found {
                            aliases.entry(alias.as_str()).or_default().push(id);
                            attach(module, id, Kind::Import, import.line, false);
                        }
                    } else if family == Grammar::JavaScript
                        && let Some(sub_file) = resolve_foreign_namespace_export(
                            target,
                            name,
                            FOREIGN_REEXPORT_HOPS,
                            &mut HashSet::new(),
                            configs,
                            &units,
                            &units_by_family,
                        )
                    {
                        let &(sub_mod, _, _) = &units[sub_file];
                        attach(module, sub_mod, Kind::Import, import.line, false);
                        ns_files.entry(alias.as_str()).or_default().push(sub_file);
                    } else if family == Grammar::Python
                        && let Some(sub_file) = python_submodule_target(
                            file,
                            &import.path,
                            name,
                            configs,
                            &units,
                            &units_by_family,
                        )
                    {
                        let &(sub_mod, _, _) = &units[sub_file];
                        attach(module, sub_mod, Kind::Import, import.line, false);
                        ns_files.entry(alias.as_str()).or_default().push(sub_file);
                    }
                }
            }
            let hcl_dir = (family == Grammar::Hcl).then(|| parent_dir_key(file));
            let go_dir = (family == Grammar::Go).then(|| parent_dir_key(file).into_owned());
            for reference in &facts.references {
                let from = match reference.from {
                    Some(id) if id < facts.definitions.len() => origin + id,
                    Some(_) => continue,
                    None => module,
                };
                let name = reference.name.as_str();
                let resolution = match reference.kind {
                    Kind::Route => {
                        let req_method = reference.qualifier.as_deref().and_then(HttpMethod::parse);
                        if has_idl_routes {
                            for ep_id in idl_symbols
                                .resolve_idl_routes(req_method, name)
                                .into_iter()
                                .flatten()
                            {
                                attach(from, ep_id, Kind::Route, reference.line, true);
                                oa_route_linked.insert((from, ep_id));
                            }
                        }
                        resolve_route_target(&routes_by_method, &routes_by_path, req_method, name)
                            .map(|id| (id, true))
                    }
                    Kind::Data => {
                        if family == Grammar::Sql {
                            only(tables_exact.get(name))
                                .map(|id| (id, false))
                                .or_else(|| only(tables.get(name)).map(|id| (id, true)))
                                .or_else(|| {
                                    name.rsplit_once('.')
                                        .and_then(|(_, short)| only(tables.get(short)))
                                        .map(|id| (id, true))
                                })
                                .or_else(|| idl_symbols.resolve_prisma_table(name))
                        } else {
                            resolve_non_sql_data(name)
                        }
                    }
                    Kind::Call if family == Grammar::Sql => only(sql_callables_exact.get(name))
                        .map(|id| (id, false))
                        .or_else(|| only(sql_callables.get(name)).map(|id| (id, true)))
                        .or_else(|| {
                            name.rsplit_once('.')
                                .and_then(|(_, short)| only(sql_callables.get(short)))
                                .map(|id| (id, true))
                        }),
                    Kind::Reference if family == Grammar::Sql => only(sql_types_exact.get(name))
                        .map(|id| (id, false))
                        .or_else(|| only(sql_types.get(name)).map(|id| (id, true)))
                        .or_else(|| {
                            name.rsplit_once('.')
                                .and_then(|(_, short)| only(sql_types.get(short)))
                                .map(|id| (id, true))
                        }),
                    _ if family == Grammar::Hcl => locals
                        .get(name)
                        .copied()
                        .flatten()
                        .map(|id| (id, false))
                        .or_else(|| {
                            only(hcl_by_dir.get(&(hcl_dir.clone()?, name))).map(|id| (id, true))
                        }),
                    _ => {
                        let resolve_wildcard = |sym: &str| -> Option<usize> {
                            if wildcard_files.is_empty() {
                                return None;
                            }
                            let mut found = Vec::new();
                            for &wf in &wildcard_files {
                                resolve_foreign_export(
                                    wf,
                                    sym,
                                    FOREIGN_REEXPORT_HOPS,
                                    &mut HashSet::new(),
                                    configs,
                                    &units,
                                    &units_by_family,
                                    &mut found,
                                );
                            }
                            if let Some(id) = unique(found.iter().copied()) {
                                return Some(id);
                            }
                            if matches!(facts.grammar, Grammar::C | Grammar::Cpp)
                                && found.len() > 1
                                && let Some(from_pos) = reference.from
                                && let Some(from_tag) = facts.definitions.get(from_pos)
                            {
                                let env_ns = overlay
                                    .parsed(cache, file)
                                    .cpp_namespaces
                                    .get(&from_pos)
                                    .map(|ns| cpp_ns_exact(ns))
                                    .filter(|ns| !ns.is_empty() && !ns.starts_with("::<"));
                                let full_scope = match env_ns {
                                    Some(prefix) => format!("{prefix}::{}", from_tag.path),
                                    None => from_tag.path.clone(),
                                };
                                let mut scope = full_scope.as_str();
                                while let Some((prefix, _)) = scope.rsplit_once("::") {
                                    let narrowed: Vec<usize> = found
                                        .iter()
                                        .copied()
                                        .filter(|&cand| {
                                            let cand_file =
                                                self.definitions[cand].location.file.as_str();
                                            let Some(&(_, cand_origin, _)) = units.get(cand_file)
                                            else {
                                                return false;
                                            };
                                            let Some(cand_pos) = cand.checked_sub(cand_origin)
                                            else {
                                                return false;
                                            };
                                            let Some(raw_ns) = overlay
                                                .parsed(cache, cand_file)
                                                .cpp_namespaces
                                                .get(&cand_pos)
                                            else {
                                                return false;
                                            };
                                            if raw_ns.starts_with("::<") {
                                                return false;
                                            }
                                            cpp_ns_exact(raw_ns) == prefix
                                                || cpp_ns_elided_inline(raw_ns)
                                                    .is_some_and(|elided| elided == prefix)
                                        })
                                        .collect();
                                    if let Some(id) = unique(narrowed.into_iter()) {
                                        return Some(id);
                                    }
                                    scope = prefix;
                                }
                            }
                            None
                        };
                        let resolve = |sym: &str| {
                            locals
                                .get(sym)
                                .copied()
                                .flatten()
                                .or_else(|| only(aliases.get(sym)))
                                .or_else(|| resolve_wildcard(sym))
                                .map(|id| (id, false))
                                .or_else(|| {
                                    go_dir.as_ref().and_then(|dir| {
                                        only(go_by_dir.get(&(dir.clone(), sym)))
                                            .map(|id| (id, true))
                                    })
                                })
                                .or_else(|| only(families.get(&(family, sym))).map(|id| (id, true)))
                        };
                        let lookup_member_on_owner =
                            |owner: usize, owner_inferred: bool| -> Option<(usize, bool)> {
                                let owner_file = &self.definitions[owner].location.file;
                                let owner_path = units
                                    .get(owner_file.as_str())
                                    .and_then(|&(_, owner_origin, owner_facts)| {
                                        owner_facts
                                            .definitions
                                            .get(owner.checked_sub(owner_origin)?)
                                    })?
                                    .path
                                    .as_str();
                                let path = format!("{owner_path}::{name}");
                                if let Some(id) =
                                    only(by_path.get(&(owner_file.as_str(), path.as_str())))
                                {
                                    return Some((id, owner_inferred));
                                }
                                if family == Grammar::Go {
                                    if let Some(id) = only(by_path.get(&(file, path.as_str()))) {
                                        return Some((id, false));
                                    }
                                    let owner_dir = parent_dir_key(owner_file).into_owned();
                                    if let Some(id) =
                                        only(go_methods_by_dir.get(&(owner_dir, path)))
                                    {
                                        return Some((id, owner_inferred));
                                    }
                                }
                                None
                            };
                        match reference
                            .target
                            .filter(|&target| target < facts.definitions.len())
                        {
                            Some(target) => Some((origin + target, false)),
                            None => {
                                if let Some(qualifier) = reference.qualifier.as_deref() {
                                    // 1. Direct namespace import call (`ns.fn()`, `m.fn()`, `pkg.Fn()`).
                                    if let Some(target_files) = ns_files.get(qualifier) {
                                        let mut found = Vec::new();
                                        for &tf in target_files {
                                            resolve_foreign_export(
                                                tf,
                                                name,
                                                FOREIGN_REEXPORT_HOPS,
                                                &mut HashSet::new(),
                                                configs,
                                                &units,
                                                &units_by_family,
                                                &mut found,
                                            );
                                        }
                                        unique(found.into_iter()).map(|id| (id, false))
                                    } else if external_ns.contains(qualifier)
                                        || external_ns.iter().any(|ext| {
                                            qualifier
                                                .strip_prefix(ext)
                                                .is_some_and(|rest| rest.starts_with('.'))
                                        })
                                    {
                                        // 2. Known external namespace (`fmt.Println`, `fs.readFile`),
                                        //    or generated IDL namespace (`pb.CreateOrderRequest`,
                                        //    `pb.OrderServiceClient.CreateOrder`,
                                        //    `orders_pb2.OrderService`) when uniquely matched.
                                        idl_symbols
                                            .resolve_member(qualifier, name)
                                            .or_else(|| idl_symbols.resolve_type(name))
                                            .or_else(|| idl_symbols.resolve_operation(name))
                                    } else if let Some((ns_targets, type_name)) =
                                        split_namespace_prefix(qualifier, &ns_files)
                                    {
                                        // 3. Namespace-qualified type member (`pkg.Server` -> `Server::Save`).
                                        let mut found = Vec::new();
                                        for &tf in ns_targets {
                                            resolve_foreign_export(
                                                tf,
                                                type_name,
                                                FOREIGN_REEXPORT_HOPS,
                                                &mut HashSet::new(),
                                                configs,
                                                &units,
                                                &units_by_family,
                                                &mut found,
                                            );
                                        }
                                        unique(found.into_iter())
                                            .and_then(|owner| lookup_member_on_owner(owner, false))
                                    } else {
                                        // 4. Type-qualified member (`svc.run()`, `this.m()`, `s.Save()`, `Outer.Inner`).
                                        let member = std::iter::successors(Some(qualifier), |q| {
                                            q.split_once('.').map(|(_, rest)| rest)
                                        })
                                        .find_map(resolve)
                                        .and_then(|(owner, inferred)| {
                                            lookup_member_on_owner(owner, inferred)
                                        })
                                        .or_else(|| {
                                            (family == Grammar::Go && !qualifier.contains('.'))
                                                .then(|| {
                                                    let path = format!("{qualifier}::{name}");
                                                    only(by_path.get(&(file, path.as_str())))
                                                        .map(|id| (id, false))
                                                })
                                                .flatten()
                                        })
                                        .or_else(|| {
                                            // Kotlin JVM file facade (`BillingKt.applyTax` -> `Billing.kt::applyTax`).
                                            if family != Grammar::Java {
                                                return None;
                                            }
                                            let seg =
                                                qualifier.rsplit('.').next().unwrap_or(qualifier);
                                            let stem = seg.strip_suffix("Kt")?;
                                            if stem.is_empty() {
                                                return None;
                                            }
                                            let mut found = Vec::new();
                                            for &unit_file in units_by_family
                                                .get(&Grammar::Java)
                                                .into_iter()
                                                .flatten()
                                            {
                                                let path = Path::new(unit_file);
                                                if path.extension().and_then(|e| e.to_str())
                                                    != Some("kt")
                                                {
                                                    continue;
                                                }
                                                let Some(file_stem) =
                                                    path.file_stem().and_then(|s| s.to_str())
                                                else {
                                                    continue;
                                                };
                                                if !file_stem.eq_ignore_ascii_case(stem) {
                                                    continue;
                                                }
                                                let Some(&(_, unit_origin, unit_facts)) =
                                                    units.get(unit_file)
                                                else {
                                                    continue;
                                                };
                                                for (idx, def) in
                                                    unit_facts.definitions.iter().enumerate()
                                                {
                                                    if def.name == name && def.path == name {
                                                        found.push(unit_origin + idx);
                                                    }
                                                }
                                            }
                                            unique(found.into_iter()).map(|id| (id, false))
                                        });
                                        let is_gql_root = matches!(
                                            qualifier,
                                            "Query" | "Mutation" | "Subscription"
                                        );
                                        member
                                            .or_else(|| {
                                                is_gql_root
                                                    .then(|| {
                                                        idl_symbols.resolve_member(qualifier, name)
                                                    })
                                                    .flatten()
                                            })
                                            .or_else(|| {
                                                if is_gql_root && resolve(qualifier).is_none() {
                                                    return None;
                                                }
                                                if reference.kind == Kind::Reference {
                                                    resolve(name)
                                                        .filter(|(id, _)| !signatures.contains(id))
                                                } else {
                                                    // Never link a qualified method call to a top-level
                                                    // local/alias function as certain; allow an
                                                    // unambiguous same-package Go method or an
                                                    // inferred unique-method fallback (e.g. inheritance).
                                                    go_dir
                                                        .as_ref()
                                                        .and_then(|dir| {
                                                            only(
                                                                go_methods_by_name_in_dir
                                                                    .get(&(dir.clone(), name)),
                                                            )
                                                            .map(|id| (id, true))
                                                        })
                                                        .or_else(|| {
                                                            only(families.get(&(family, name)))
                                                                .filter(|id| {
                                                                    !signatures.contains(id)
                                                                        && self.definitions[*id]
                                                                            .kind
                                                                            == "method"
                                                                })
                                                                .map(|id| (id, true))
                                                        })
                                                }
                                            })
                                            .or_else(|| {
                                                idl_symbols
                                                    .resolve_member(qualifier, name)
                                                    .or_else(|| {
                                                        (reference.kind == Kind::Reference)
                                                            .then(|| idl_symbols.resolve_type(name))
                                                            .flatten()
                                                    })
                                                    .or_else(|| idl_symbols.resolve_operation(name))
                                            })
                                    }
                                } else {
                                    // Unqualified reference/call: an interface or type alias
                                    // member is named only through its type, never guessed.
                                    resolve(name)
                                        .filter(|(id, _)| !signatures.contains(id))
                                        .or_else(|| idl_symbols.resolve_type(name))
                                        .or_else(|| idl_symbols.resolve_operation(name))
                                        .or_else(|| {
                                            (reference.kind == Kind::Reference)
                                                .then(|| idl_symbols.resolve_channel(name))
                                                .flatten()
                                        })
                                }
                            }
                        }
                    }
                };
                if let Some((to, inferred)) = resolution
                    && (family != Grammar::Sql || to != from)
                {
                    attach(from, to, reference.kind, reference.line, inferred);
                }
            }
        }

        // Bridge unambiguous C/C++ header declarations (`*.h`, `*.hpp`, `*.hh`, `*.hxx`)
        // to their out-of-line implementations (`*.c`, `*.cpp`, `*.cc`, `*.cxx`, `*.mm`)
        // when the implementation includes the header (directly or transitively).
        if !c_cpp_includes.is_empty() {
            let mut hdr_callables =
                HashMap::<&str, HashMap<String, Vec<(usize, &str, bool)>>>::new();
            let mut hdr_callables_inline =
                HashMap::<&str, HashMap<String, Vec<(usize, &str, bool)>>>::new();
            for (&file, &(_, origin, facts)) in &units {
                if !matches!(facts.grammar, Grammar::C | Grammar::Cpp) || !is_c_cpp_header(file) {
                    continue;
                }
                let parsed = overlay.parsed(cache, file);
                let map = hdr_callables.entry(file).or_default();
                let inline_map = hdr_callables_inline.entry(file).or_default();
                for (pos, tag) in facts.definitions.iter().enumerate() {
                    if !matches!(tag.kind.as_str(), "function" | "method") {
                        continue;
                    }
                    let ns = parsed.cpp_namespaces.get(&pos).map(String::as_str);
                    if matches!(ns, Some("::<anon>" | "::<static>")) {
                        continue;
                    }
                    let (canonical, has_ns, elided_canonical) = match ns {
                        Some(prefix) if !prefix.is_empty() => {
                            let exact = cpp_ns_exact(prefix);
                            let elided = cpp_ns_elided_inline(prefix).map(|e| {
                                if e.is_empty() {
                                    tag.path.clone()
                                } else {
                                    format!("{e}::{}", tag.path)
                                }
                            });
                            (format!("{exact}::{}", tag.path), true, elided)
                        }
                        _ => (tag.path.clone(), false, None),
                    };
                    map.entry(canonical).or_default().push((
                        origin + pos,
                        tag.kind.as_str(),
                        has_ns,
                    ));
                    if let Some(elided_key) = elided_canonical {
                        inline_map.entry(elided_key).or_default().push((
                            origin + pos,
                            tag.kind.as_str(),
                            has_ns,
                        ));
                    }
                }
            }

            let mut candidates_by_decl = BTreeMap::<usize, Vec<usize>>::new();
            for (&impl_file, &(_, origin, facts)) in &units {
                if !matches!(facts.grammar, Grammar::C | Grammar::Cpp) || !is_c_cpp_impl(impl_file)
                {
                    continue;
                }
                let Some(direct) = c_cpp_includes.get(impl_file) else {
                    continue;
                };
                // Transitive workspace headers included by `impl_file`.
                let mut included = BTreeSet::<&str>::new();
                let mut queue = VecDeque::<&str>::new();
                for &hdr in direct {
                    if included.insert(hdr) {
                        queue.push_back(hdr);
                    }
                }
                while let Some(hdr) = queue.pop_front() {
                    if let Some(nexts) = c_cpp_includes.get(hdr) {
                        for &next_hdr in nexts {
                            if is_c_cpp_header(next_hdr) && included.insert(next_hdr) {
                                queue.push_back(next_hdr);
                            }
                        }
                    }
                }
                if included.is_empty() {
                    continue;
                }

                let parsed = overlay.parsed(cache, impl_file);
                let mut impl_callables =
                    HashMap::<String, Vec<(usize, &str, bool, Option<String>)>>::new();
                for (pos, tag) in facts.definitions.iter().enumerate() {
                    if !matches!(tag.kind.as_str(), "function" | "method") {
                        continue;
                    }
                    let ns = parsed.cpp_namespaces.get(&pos).map(String::as_str);
                    if matches!(ns, Some("::<anon>" | "::<static>")) {
                        continue;
                    }
                    let (canonical, elided_canonical) = match ns {
                        Some(prefix) if !prefix.is_empty() => {
                            let exact = cpp_ns_exact(prefix);
                            let elided = cpp_ns_elided_inline(prefix).map(|e| {
                                if e.is_empty() {
                                    tag.path.clone()
                                } else {
                                    format!("{e}::{}", tag.path)
                                }
                            });
                            (format!("{exact}::{}", tag.path), elided)
                        }
                        _ => (tag.path.clone(), None),
                    };
                    impl_callables.entry(canonical).or_default().push((
                        origin + pos,
                        tag.kind.as_str(),
                        tag.path.contains("::"),
                        elided_canonical,
                    ));
                }

                let match_in_table = |table: &HeaderCallables<'_>,
                                      key: &str,
                                      impl_kind: &str,
                                      impl_has_scope: bool|
                 -> (bool, Vec<usize>) {
                    let mut matching_decls = Vec::<usize>::new();
                    let mut ambiguous_hdr = false;
                    for &hdr in &included {
                        let Some(entries) = table.get(hdr).and_then(|m| m.get(key)) else {
                            continue;
                        };
                        if entries.len() != 1 {
                            ambiguous_hdr = true;
                            break;
                        }
                        let (decl_id, decl_kind, decl_has_ns) = entries[0];
                        let kind_matches = decl_kind == impl_kind
                            || (decl_kind == "function"
                                && decl_has_ns
                                && impl_kind == "method"
                                && impl_has_scope);
                        if kind_matches {
                            matching_decls.push(decl_id);
                        }
                    }
                    (ambiguous_hdr, matching_decls)
                };

                for (canonical, impl_entries) in impl_callables {
                    if impl_entries.len() != 1 {
                        continue;
                    }
                    let (impl_id, impl_kind, impl_has_scope, impl_elided) = &impl_entries[0];
                    let (mut ambiguous_hdr, mut matching_decls) =
                        match_in_table(&hdr_callables, &canonical, impl_kind, *impl_has_scope);
                    if !ambiguous_hdr && matching_decls.is_empty() {
                        (ambiguous_hdr, matching_decls) = match_in_table(
                            &hdr_callables_inline,
                            &canonical,
                            impl_kind,
                            *impl_has_scope,
                        );
                    }
                    if !ambiguous_hdr
                        && matching_decls.is_empty()
                        && let Some(elided_key) = impl_elided.as_deref()
                    {
                        (ambiguous_hdr, matching_decls) =
                            match_in_table(&hdr_callables, elided_key, impl_kind, *impl_has_scope);
                    }
                    if !ambiguous_hdr && matching_decls.len() == 1 {
                        candidates_by_decl
                            .entry(matching_decls[0])
                            .or_default()
                            .push(*impl_id);
                    }
                }
            }

            let mut bridge_seen = HashSet::<(usize, usize, u8, usize)>::new();
            for (decl_id, impl_ids) in candidates_by_decl {
                if impl_ids.len() != 1 {
                    continue;
                }
                let impl_id = impl_ids[0];
                let impl_file = self.definitions[impl_id].location.file.clone();
                let impl_line = self.definitions[impl_id].declaration;
                Self::push_unique_edge(
                    &mut self.edges,
                    &mut bridge_seen,
                    &impl_file,
                    decl_id,
                    impl_id,
                    Kind::Method,
                    impl_line,
                    false,
                );
            }
        }

        if has_openapi || has_asyncapi {
            let mut api_def_seen = HashSet::<(usize, usize, u8, usize)>::new();
            for &family in units_by_family.keys() {
                if matches!(family, Grammar::Sql | Grammar::Hcl) {
                    continue;
                }
                if has_openapi {
                    for (&schema_name, ids) in &idl_symbols.openapi_schemas {
                        let Some(schema_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_schema_name(schema_name) {
                            continue;
                        }
                        if let Some(def_id) = only(foreign_oa_types.get(&(family, schema_name))) {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                schema_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (&op_name, ids) in &idl_symbols.openapi_ops {
                        let Some(ep_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_op_name(op_name) {
                            continue;
                        }
                        let compact = compact_ident_ascii(op_name);
                        let matched =
                            only(foreign_oa_callables.get(&(family, op_name))).or_else(|| {
                                (compact.len() >= 5)
                                    .then(|| {
                                        only(foreign_oa_callables_compact.get(&(family, compact)))
                                    })
                                    .flatten()
                            });
                        if let Some(def_id) = matched
                            && !oa_route_linked.contains(&(def_id, ep_id))
                        {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                ep_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                }
                if has_asyncapi {
                    for (&schema_name, ids) in &idl_symbols.asyncapi_schemas {
                        let Some(schema_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_schema_name(schema_name) {
                            continue;
                        }
                        if let Some(def_id) = only(foreign_oa_types.get(&(family, schema_name))) {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                schema_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (&msg_name, ids) in &idl_symbols.asyncapi_messages {
                        if idl_symbols.asyncapi_schemas.contains_key(msg_name) {
                            continue;
                        }
                        let Some(msg_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_openapi_schema_name(msg_name) {
                            continue;
                        }
                        if let Some(def_id) = only(foreign_oa_types.get(&(family, msg_name))) {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                msg_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (&op_name, ids) in &idl_symbols.asyncapi_ops {
                        let Some(op_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        if is_generic_asyncapi_op_name(op_name) {
                            continue;
                        }
                        let compact = compact_ident_ascii(op_name);
                        let matched =
                            only(foreign_oa_callables.get(&(family, op_name))).or_else(|| {
                                (compact.len() >= 5)
                                    .then(|| {
                                        only(foreign_oa_callables_compact.get(&(family, compact)))
                                    })
                                    .flatten()
                            });
                        if let Some(def_id) = matched {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                op_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                    for (compact_ch, ids) in &idl_symbols.asyncapi_channels_compact {
                        let Some(ch_id) = unique(ids.iter().copied()) else {
                            continue;
                        };
                        let matched =
                            only(foreign_api_consts_compact.get(&(family, compact_ch.clone())))
                                .or_else(|| {
                                    only(
                                        foreign_oa_callables_compact
                                            .get(&(family, compact_ch.clone())),
                                    )
                                })
                                .or_else(|| {
                                    only(
                                        foreign_api_types_compact
                                            .get(&(family, compact_ch.clone())),
                                    )
                                });
                        if let Some(def_id) = matched {
                            let def = &self.definitions[def_id];
                            let file = def.location.file.clone();
                            let line = def.declaration;
                            Self::push_unique_edge(
                                &mut self.edges,
                                &mut api_def_seen,
                                &file,
                                def_id,
                                ch_id,
                                Kind::Reference,
                                line,
                                true,
                            );
                        }
                    }
                }
            }
        }
    }

    fn add_file_definition(&mut self, file: &str, lines: usize) -> usize {
        self.add_definition(
            file,
            Definition {
                qualified: display_path(file).into_owned(),
                kind: "file".into(),
                location: Location {
                    file: file.to_owned(),
                    start: 1,
                    end: lines,
                },
                declaration: 1,
                test: false,
            },
        )
    }

    fn add_polyglot_definition(&mut self, file: &str, tag: &polyglot::Definition) -> usize {
        self.add_definition(
            &tag.name,
            Definition {
                qualified: display_path(&format!("{file}::{}", tag.path)).into_owned(),
                kind: tag.kind.clone(),
                location: Location {
                    file: file.to_owned(),
                    start: tag.start,
                    end: tag.end,
                },
                declaration: tag.declaration,
                test: tag.test,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn push_unique_edge(
        edges: &mut Vec<Edge>,
        seen: &mut HashSet<(usize, usize, u8, usize)>,
        file: &str,
        from: usize,
        to: usize,
        kind: Kind,
        line: usize,
        inferred: bool,
    ) {
        if seen.insert((from, to, kind as u8, line)) {
            edges.push(Edge {
                from: Some(from),
                to,
                kind,
                inferred,
                location: Location {
                    file: file.to_owned(),
                    start: line,
                    end: line,
                },
            });
        }
    }

    fn add_idl<'a>(
        &mut self,
        cache: &'a Cache,
        overlay: &'a Overlay,
        restored: &mut Vec<(usize, usize)>,
    ) -> IdlSymbols<'a> {
        let mut units = BTreeMap::<&'a str, (usize, usize, &'a idl_graph::IdlFacts)>::new();
        let mut by_lang_files = BTreeMap::<IdlLanguage, Vec<&'a str>>::new();
        let mut by_lang_top = BTreeMap::<(IdlLanguage, &'a str), Vec<usize>>::new();
        let mut by_lang_all = BTreeMap::<(IdlLanguage, &'a str), Vec<usize>>::new();
        let mut by_file_path = HashMap::<(&'a str, &'a str), Vec<usize>>::new();
        let mut symbols = IdlSymbols::default();

        for file in cache.files.keys() {
            let Some(facts) = &overlay.parsed(cache, file).idl else {
                continue;
            };
            let module = self.add_file_definition(file, facts.lines);
            let origin = self.definitions.len();
            units.insert(file.as_str(), (module, origin, facts));
            by_lang_files
                .entry(facts.language)
                .or_default()
                .push(file.as_str());
            for (position, tag) in facts.definitions.iter().enumerate() {
                if let Some(entry) = overlay.restores(file, position) {
                    restored.push((entry, self.definitions.len()));
                }
                let id = self.add_polyglot_definition(file, tag);
                by_file_path
                    .entry((file.as_str(), tag.path.as_str()))
                    .or_default()
                    .push(id);
                by_lang_all
                    .entry((facts.language, tag.name.as_str()))
                    .or_default()
                    .push(id);
                if tag.name == tag.path {
                    by_lang_top
                        .entry((facts.language, tag.name.as_str()))
                        .or_default()
                        .push(id);
                    symbols
                        .top_by_name
                        .entry(tag.name.as_str())
                        .or_default()
                        .push(id);
                    if facts.language == IdlLanguage::Prisma
                        && matches!(tag.kind.as_str(), "model" | "view")
                    {
                        symbols.prisma_models.push(id);
                        symbols
                            .prisma_tables
                            .entry(tag.name.to_ascii_lowercase())
                            .or_default()
                            .push(id);
                        symbols
                            .prisma_tables_compact
                            .entry(compact_ident_ascii(&tag.name))
                            .or_default()
                            .push(id);
                    } else if facts.language == IdlLanguage::OpenApi {
                        if tag.kind == "schema" {
                            symbols
                                .openapi_schemas
                                .entry(tag.name.as_str())
                                .or_default()
                                .push(id);
                        } else if tag.kind == "endpoint"
                            && !tag.name.contains(' ')
                            && !tag.name.starts_with('/')
                        {
                            symbols
                                .openapi_ops
                                .entry(tag.name.as_str())
                                .or_default()
                                .push(id);
                            symbols
                                .openapi_ops_compact
                                .entry(compact_ident_ascii(&tag.name))
                                .or_default()
                                .push(id);
                        }
                    } else if facts.language == IdlLanguage::AsyncApi {
                        match tag.kind.as_str() {
                            "schema" => {
                                symbols
                                    .asyncapi_schemas
                                    .entry(tag.name.as_str())
                                    .or_default()
                                    .push(id);
                            }
                            "message" => {
                                symbols
                                    .asyncapi_messages
                                    .entry(tag.name.as_str())
                                    .or_default()
                                    .push(id);
                            }
                            "operation" if !tag.name.contains(' ') && !tag.name.contains('/') => {
                                symbols
                                    .asyncapi_ops
                                    .entry(tag.name.as_str())
                                    .or_default()
                                    .push(id);
                                symbols
                                    .asyncapi_ops_compact
                                    .entry(compact_ident_ascii(&tag.name))
                                    .or_default()
                                    .push(id);
                            }
                            "channel" => {
                                let ch_entry = symbols
                                    .asyncapi_channels
                                    .entry(tag.name.as_str())
                                    .or_default();
                                if !ch_entry.contains(&id) {
                                    ch_entry.push(id);
                                }
                                if let Some(compact) = compact_topic_ident(&tag.name) {
                                    let entry = symbols
                                        .asyncapi_channels_compact
                                        .entry(compact)
                                        .or_default();
                                    if !entry.contains(&id) {
                                        entry.push(id);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some((owner, member)) = tag.path.rsplit_once("::") {
                    let owner_short = owner.rsplit("::").next().unwrap_or(owner);
                    symbols
                        .member_by_owner
                        .entry((owner_short, member))
                        .or_default()
                        .push(id);
                    symbols
                        .member_by_owner_ci
                        .entry((owner_short, compact_ident_ascii(member)))
                        .or_default()
                        .push(id);
                }
            }
            if facts.language == IdlLanguage::Prisma {
                for reference in &facts.references {
                    if reference.kind != Kind::Data {
                        continue;
                    }
                    let Some(from_idx) = reference.from.filter(|&i| i < facts.definitions.len())
                    else {
                        continue;
                    };
                    let id = origin + from_idx;
                    let full_lower = reference.name.to_ascii_lowercase();
                    let entry = symbols.prisma_tables.entry(full_lower.clone()).or_default();
                    if !entry.contains(&id) {
                        entry.push(id);
                    }
                    let short = reference
                        .name
                        .rsplit_once('.')
                        .map_or(reference.name.as_str(), |(_, s)| s);
                    let short_lower = short.to_ascii_lowercase();
                    if short_lower != full_lower {
                        let entry = symbols.prisma_tables.entry(short_lower).or_default();
                        if !entry.contains(&id) {
                            entry.push(id);
                        }
                    }
                    let compact = compact_ident_ascii(short);
                    if !compact.is_empty() {
                        let entry = symbols.prisma_tables_compact.entry(compact).or_default();
                        if !entry.contains(&id) {
                            entry.push(id);
                        }
                    }
                    symbols.prisma_mapped_tables.push((
                        id,
                        reference.name.as_str(),
                        file.as_str(),
                        reference.line,
                    ));
                }
            } else if matches!(facts.language, IdlLanguage::OpenApi | IdlLanguage::Protobuf) {
                let (by_method, by_path) = if facts.language == IdlLanguage::OpenApi {
                    (
                        &mut symbols.openapi_routes_by_method,
                        &mut symbols.openapi_routes_by_path,
                    )
                } else {
                    (
                        &mut symbols.proto_routes_by_method,
                        &mut symbols.proto_routes_by_path,
                    )
                };
                for route in &facts.routes {
                    if route.handler >= facts.definitions.len() {
                        continue;
                    }
                    let id = origin + route.handler;
                    let m_entry = by_method
                        .entry((route.method, route.path.clone()))
                        .or_default();
                    if !m_entry.contains(&id) {
                        m_entry.push(id);
                    }
                    let p_entry = by_path.entry(route.path.clone()).or_default();
                    if !p_entry.contains(&id) {
                        p_entry.push(id);
                    }
                    let n_entry = self.by_name.entry(route.path.clone()).or_default();
                    if !n_entry.contains(&id) {
                        n_entry.push(id);
                    }
                }
            } else if facts.language == IdlLanguage::AsyncApi {
                for (def_idx, addr) in &facts.channel_addresses {
                    if *def_idx >= facts.definitions.len() {
                        continue;
                    }
                    let id = origin + *def_idx;
                    let n_entry = self.by_name.entry(addr.clone()).or_default();
                    if !n_entry.contains(&id) {
                        n_entry.push(id);
                    }
                    let ch_entry = symbols.asyncapi_channels.entry(addr.as_str()).or_default();
                    if !ch_entry.contains(&id) {
                        ch_entry.push(id);
                    }
                    if let Some(compact) = compact_topic_ident(addr) {
                        let entry = symbols
                            .asyncapi_channels_compact
                            .entry(compact)
                            .or_default();
                        if !entry.contains(&id) {
                            entry.push(id);
                        }
                    }
                }
            }
        }

        if units.is_empty() {
            return symbols;
        }

        let proto_files = by_lang_files
            .get(&IdlLanguage::Protobuf)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // Precompute direct resolved `.proto` imports so transitive `import public`
        // chains can be expanded cleanly.
        let mut proto_direct_imports = HashMap::<&'a str, Vec<(&'a str, usize, bool)>>::new();
        for (&file, &(_, _, facts)) in &units {
            if facts.language != IdlLanguage::Protobuf || facts.imports.is_empty() {
                continue;
            }
            let mut resolved = Vec::new();
            for import in &facts.imports {
                if let Some(target) = proto_import_target(file, &import.path, &units, proto_files) {
                    resolved.push((target, import.line, import.reexport));
                }
            }
            if !resolved.is_empty() {
                proto_direct_imports.insert(file, resolved);
            }
        }

        let mut seen = HashSet::new();
        for (&file, &(module, origin, facts)) in &units {
            let mut attach = |from, to, kind, line, inferred| {
                Self::push_unique_edge(
                    &mut self.edges,
                    &mut seen,
                    file,
                    from,
                    to,
                    kind,
                    line,
                    inferred,
                );
            };

            let mut imported_files = Vec::<&'a str>::new();
            if let Some(direct) = proto_direct_imports.get(file) {
                let mut visited = HashSet::<&'a str>::from([file]);
                let mut queue = VecDeque::<(&'a str, u8)>::new();
                for &(target, line, _) in direct {
                    let &(target_module, _, _) = &units[target];
                    attach(module, target_module, Kind::Import, line, false);
                    if visited.insert(target) {
                        imported_files.push(target);
                        queue.push_back((target, FOREIGN_REEXPORT_HOPS));
                    }
                }
                while let Some((curr, hops)) = queue.pop_front() {
                    if hops == 0 {
                        continue;
                    }
                    if let Some(nexts) = proto_direct_imports.get(curr) {
                        for &(next_target, _, is_public) in nexts {
                            if is_public && visited.insert(next_target) {
                                imported_files.push(next_target);
                                queue.push_back((next_target, hops - 1));
                            }
                        }
                    }
                }
            }

            if facts.language == IdlLanguage::OpenApi {
                for import in &facts.imports {
                    if let Some(target) = openapi_import_target(file, &import.path, &units) {
                        let &(target_module, _, _) = &units[target];
                        attach(module, target_module, Kind::Import, import.line, false);
                    }
                }
            } else if facts.language == IdlLanguage::AsyncApi {
                for import in &facts.imports {
                    if let Some(target) = asyncapi_import_target(file, &import.path, &units) {
                        let &(target_module, _, _) = &units[target];
                        attach(module, target_module, Kind::Import, import.line, false);
                    }
                }
            }

            if facts.language == IdlLanguage::Protobuf
                && !facts.routes.is_empty()
                && !symbols.openapi_routes_by_path.is_empty()
            {
                for route in &facts.routes {
                    if route.handler >= facts.definitions.len() {
                        continue;
                    }
                    if let Some(ep_id) = symbols.resolve_openapi_route(route.method, &route.path) {
                        let rpc_id = origin + route.handler;
                        let line = facts.definitions[route.handler].declaration;
                        attach(rpc_id, ep_id, Kind::Route, line, true);
                    }
                }
            }

            let lookup_in_imported = |path_or_name: &str| -> Option<usize> {
                let mut matches = Vec::new();
                for &imp_file in &imported_files {
                    if let Some(ids) = by_file_path.get(&(imp_file, path_or_name)) {
                        matches.extend_from_slice(ids);
                    }
                }
                unique(matches.into_iter())
            };

            for reference in &facts.references {
                let from = match reference.from {
                    Some(id) if id < facts.definitions.len() => origin + id,
                    Some(_) => continue,
                    None => {
                        if facts.language == IdlLanguage::GraphQl
                            && let Some(ext_owner) = reference.qualifier.as_deref()
                        {
                            only(by_lang_top.get(&(IdlLanguage::GraphQl, ext_owner)))
                                .unwrap_or(module)
                        } else {
                            module
                        }
                    }
                };
                let name = reference.name.as_str();
                let resolution = match reference
                    .target
                    .filter(|&target| target < facts.definitions.len())
                {
                    Some(target) => Some((origin + target, false)),
                    None => match facts.language {
                        IdlLanguage::Protobuf => {
                            let is_wkt = reference.qualifier.as_deref().is_some_and(|q| {
                                q == "google.protobuf" || q.starts_with("google.protobuf.")
                            });
                            if is_wkt {
                                let mut matches = Vec::new();
                                for &imp_file in &imported_files {
                                    let norm = imp_file.replace('\\', "/");
                                    if (norm.starts_with("google/protobuf/")
                                        || norm.contains("/google/protobuf/"))
                                        && let Some(ids) = by_file_path.get(&(imp_file, name))
                                    {
                                        matches.extend_from_slice(ids);
                                    }
                                }
                                unique(matches.into_iter()).map(|id| (id, false))
                            } else {
                                let owner_path = reference
                                    .from
                                    .and_then(|id| facts.definitions.get(id))
                                    .map(|def| def.path.as_str());
                                let mut hit: Option<(usize, bool)> = None;
                                if let Some(qual) = reference.qualifier.as_deref() {
                                    // Try progressively stripping leading package segments
                                    // (e.g. `acme.v1.Outer.Inner` -> `Outer::Inner`).
                                    let mut tail = Some(qual);
                                    while let Some(q) = tail {
                                        let nested_path =
                                            format!("{}::{name}", q.replace('.', "::"));
                                        if let Some(id) =
                                            only(by_file_path.get(&(file, nested_path.as_str())))
                                        {
                                            hit = Some((id, false));
                                            break;
                                        }
                                        if let Some(id) = lookup_in_imported(&nested_path) {
                                            hit = Some((id, false));
                                            break;
                                        }
                                        tail = q.split_once('.').map(|(_, rest)| rest);
                                    }
                                } else if let Some(mut scope) = owner_path {
                                    // Check enclosing nested scopes inside the same file first.
                                    loop {
                                        let nested_path = format!("{scope}::{name}");
                                        if let Some(id) =
                                            only(by_file_path.get(&(file, nested_path.as_str())))
                                        {
                                            hit = Some((id, false));
                                            break;
                                        }
                                        match scope.rsplit_once("::") {
                                            Some((parent, _)) => scope = parent,
                                            None => break,
                                        }
                                    }
                                }
                                if hit.is_none() && reference.qualifier.is_none() {
                                    hit =
                                        only(by_file_path.get(&(file, name))).map(|id| (id, false));
                                }
                                if hit.is_none() {
                                    hit = lookup_in_imported(name).map(|id| (id, false));
                                }
                                if hit.is_none() {
                                    hit = only(by_lang_top.get(&(IdlLanguage::Protobuf, name)))
                                        .map(|id| (id, true));
                                }
                                hit
                            }
                        }
                        IdlLanguage::GraphQl | IdlLanguage::Prisma => {
                            if facts.language == IdlLanguage::Prisma && reference.kind == Kind::Data
                            {
                                None
                            } else {
                                only(by_file_path.get(&(file, name)))
                                    .or_else(|| only(by_lang_top.get(&(facts.language, name))))
                                    .or_else(|| only(by_lang_all.get(&(facts.language, name))))
                                    .map(|id| (id, false))
                            }
                        }
                        IdlLanguage::OpenApi => {
                            if let Some(ext_path) = reference.qualifier.as_deref() {
                                openapi_import_target(file, ext_path, &units)
                                    .and_then(|target| only(by_file_path.get(&(target, name))))
                                    .map(|id| (id, false))
                            } else {
                                only(by_file_path.get(&(file, name))).map(|id| (id, false))
                            }
                        }
                        IdlLanguage::AsyncApi => {
                            if let Some(ext_ref) = reference.qualifier.as_deref() {
                                let (ext_path, kind_hint) = match ext_ref.rsplit_once('#') {
                                    Some((p, k))
                                        if matches!(
                                            k,
                                            "channel" | "operation" | "message" | "schema"
                                        ) =>
                                    {
                                        (p, Some(k))
                                    }
                                    _ => (ext_ref, None),
                                };
                                asyncapi_import_target(file, ext_path, &units)
                                    .and_then(|target| {
                                        let ids = by_file_path.get(&(target, name))?;
                                        only(Some(ids)).or_else(|| {
                                            let want = kind_hint?;
                                            unique(
                                                ids.iter().copied().filter(|&id| {
                                                    self.definitions[id].kind == want
                                                }),
                                            )
                                        })
                                    })
                                    .map(|id| (id, false))
                            } else {
                                only(by_file_path.get(&(file, name))).map(|id| (id, false))
                            }
                        }
                    },
                };
                if let Some((to, inferred)) = resolution
                    && to != from
                {
                    attach(from, to, reference.kind, reference.line, inferred);
                }
            }
        }

        symbols
    }

    fn add_helm(&mut self, cache: &Cache, overlay: &Overlay, restored: &mut Vec<(usize, usize)>) {
        let mut units = BTreeMap::new();
        let mut chart_values = BTreeMap::<(&str, &str), Vec<usize>>::new();
        let mut chart_helpers = BTreeMap::<(&str, &str), Vec<usize>>::new();
        let mut all_helpers = BTreeMap::<&str, Vec<usize>>::new();
        for file in cache.files.keys() {
            let Some(facts) = &overlay.parsed(cache, file).helm else {
                continue;
            };
            let module = self.add_file_definition(file, facts.lines);
            let origin = self.definitions.len();
            units.insert(file.as_str(), (module, origin, facts));
            for (position, tag) in facts.definitions.iter().enumerate() {
                if let Some(entry) = overlay.restores(file, position) {
                    restored.push((entry, self.definitions.len()));
                }
                let id = self.add_polyglot_definition(file, tag);
                match tag.kind.as_str() {
                    "value" => {
                        chart_values
                            .entry((facts.chart_root.as_str(), tag.name.as_str()))
                            .or_default()
                            .push(id);
                    }
                    "template" => {
                        chart_helpers
                            .entry((facts.chart_root.as_str(), tag.name.as_str()))
                            .or_default()
                            .push(id);
                        all_helpers.entry(tag.name.as_str()).or_default().push(id);
                    }
                    _ => {}
                }
            }
        }
        let mut seen = HashSet::new();
        for (&file, &(module, origin, facts)) in &units {
            let chart = facts.chart_root.as_str();
            let mut attach = |from, to, kind, line, inferred| {
                Self::push_unique_edge(
                    &mut self.edges,
                    &mut seen,
                    file,
                    from,
                    to,
                    kind,
                    line,
                    inferred,
                );
            };
            for reference in &facts.references {
                let from = match reference.from {
                    Some(id) if id < facts.definitions.len() => origin + id,
                    Some(_) => continue,
                    None => module,
                };
                let name = reference.name.as_str();
                match reference.kind {
                    Kind::Reference => {
                        if let Some(ids) = chart_values.get(&(chart, name)) {
                            for &to in ids {
                                attach(from, to, Kind::Reference, reference.line, false);
                            }
                        } else {
                            let mut candidate = name;
                            while let Some((parent, _)) = candidate.rsplit_once('.') {
                                if parent == "values" {
                                    break;
                                }
                                if let Some(ids) = chart_values.get(&(chart, parent)) {
                                    for &to in ids {
                                        attach(from, to, Kind::Reference, reference.line, true);
                                    }
                                    break;
                                }
                                candidate = parent;
                            }
                        }
                    }
                    Kind::Call => {
                        if let Some(to) = only(chart_helpers.get(&(chart, name))) {
                            attach(from, to, Kind::Call, reference.line, false);
                        } else if let Some(to) = only(all_helpers.get(name)) {
                            attach(from, to, Kind::Call, reference.line, true);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn add_definition(&mut self, name: &str, definition: Definition) -> usize {
        let id = self.definitions.len();
        self.by_file
            .entry(definition.location.file.clone())
            .or_default()
            .push(id);
        self.by_name.entry(name.to_owned()).or_default().push(id);
        self.definitions.push(definition);
        id
    }

    /// Selects one definition by name, qualified name, or `NAME@FILE:LINE` for
    /// definitions that share a qualified name, such as cfg-gated twins.
    pub fn select(&self, name: &str) -> Result<usize> {
        self.select_where(name, |_| true)
    }

    /// [`Index::select`] among the definitions in files `keep` accepts, as
    /// `query --exclude` leaves some files out. The names it suggests and the
    /// skipped files it mentions come from those files too.
    pub fn select_where(&self, name: &str, keep: impl Fn(&str) -> bool) -> Result<usize> {
        let kept = |id: usize| keep(&self.definitions[id].location.file);
        let name = name.trim_start_matches("::");
        if let Some((symbol, place)) = name.rsplit_once('@')
            && let Some((file, line)) = place.rsplit_once(':')
            && let Ok(line) = line.parse::<usize>()
            && self.by_file.contains_key(file)
        {
            let here = Location {
                file: file.to_owned(),
                start: line,
                end: line,
            };
            let mut selected = self.select_all(symbol);
            if selected.is_empty()
                && let Some(short) = symbol
                    .strip_prefix(file)
                    .and_then(|rest| rest.strip_prefix("::"))
                && !short.contains("::")
            {
                selected = self.select_all(short);
            }
            return self
                .at(&here)
                .into_iter()
                .find(|&id| selected.contains(&id) && kept(id))
                .with_context(|| format!("symbol not found: {symbol} at {file}:{line}"));
        }
        let all = self.select_all(name);
        let matches: Vec<usize> = all.iter().copied().filter(|&id| kept(id)).collect();
        match matches.as_slice() {
            [symbol] => Ok(*symbol),
            [first, second] if self.c_cpp_impl_of(*first) == Some(*second) => Ok(*second),
            [first, second] if self.c_cpp_impl_of(*second) == Some(*first) => Ok(*first),
            [] => Err(anyhow!(
                "symbol not found: {name}{}{}{}",
                match all.len() {
                    0 => String::new(),
                    1 => "\nIts only definition is in an excluded file.".to_owned(),
                    count => format!("\nAll {count} of its definitions are in excluded files."),
                },
                self.skipped_note_where(true, &keep)
                    .map_or_else(String::new, |note| format!("\n{note}")),
                self.near_names(name, &keep)
                    .map_or_else(String::new, |near| format!("\nDid you mean: {near}"))
            )),
            many => {
                let mut names = BTreeMap::<&str, usize>::new();
                for &id in many {
                    *names.entry(&self.definitions[id].qualified).or_default() += 1;
                }
                let mut locations = many
                    .iter()
                    .take(12)
                    .map(|&id| {
                        let definition = &self.definitions[id];
                        let location = &definition.location;
                        let selector = if names[definition.qualified.as_str()] > 1 {
                            format!(
                                " (select {}@{}:{})",
                                definition.qualified, location.file, location.start
                            )
                        } else {
                            String::new()
                        };
                        format!("  {} at {location}{selector}", definition.qualified)
                    })
                    .collect::<Vec<_>>();
                if many.len() > 12 {
                    locations.push(format!("  … and {} more", many.len() - 12));
                }
                Err(anyhow!("ambiguous symbol {name}\n{}", locations.join("\n")))
            }
        }
    }

    /// The grammar the index parsed a file with, which for extensionless
    /// scripts comes from their `#!` line. An index built with removed
    /// definitions restored answers from the file name alone.
    pub fn grammar(&self, file: &str) -> Option<Grammar> {
        match &self.source {
            Some(source) => source.grammar(file),
            None => Grammar::for_file(file),
        }
    }

    /// The IDL/API schema language the index parsed a file with, including
    /// content-sniffed OpenAPI/Swagger specs in `.yaml`, `.yml`, and `.json`.
    pub fn idl_language(&self, file: &str) -> Option<IdlLanguage> {
        match &self.source {
            Some(source) => source.idl_language(file),
            None => IdlLanguage::for_file(file),
        }
    }

    /// Whether `file` is an indexed IDL/OpenAPI schema or SQL schema file.
    pub(crate) fn is_schema_file(&self, file: &str) -> bool {
        self.idl_language(file).is_some() || Grammar::for_file(file) == Some(Grammar::Sql)
    }

    /// Names files that were left out of the index, for a search that found
    /// nothing. A symbol search only mentions files that could define symbols.
    pub fn skipped_note(&self, symbols: bool) -> Option<String> {
        self.skipped_note_where(symbols, |_| true)
    }

    /// [`Index::skipped_note`] for the skipped files `keep` accepts, such as
    /// those a narrowed search would have read.
    pub fn skipped_note_where(&self, symbols: bool, keep: impl Fn(&str) -> bool) -> Option<String> {
        let skipped: Vec<_> = self
            .refresh
            .skipped
            .iter()
            .filter(|(file, reason)| {
                keep(file)
                    && (!symbols
                        || reason.starts_with("unreadable")
                        || is_rust(file)
                        || Grammar::for_file(file).is_some()
                        || IdlLanguage::for_file(file).is_some())
            })
            .collect();
        let (file, reason) = skipped.first()?;
        let more = match skipped.len() {
            1 => String::new(),
            count => format!(" and {} more", count - 1),
        };
        Some(format!(
            "Not indexed: {file} ({reason}){more}. Run {} index to list them.",
            self.justless
        ))
    }

    /// Up to five indexed names that share the most words with a name that was not
    /// found, such as `pipe_parts` for `pipe_stage`, so a guess can be corrected
    /// without falling back to grep.
    fn near_names(&self, name: &str, keep: impl Fn(&str) -> bool) -> Option<String> {
        let short = name
            .rsplit("::")
            .next()
            .unwrap_or(name)
            .to_ascii_lowercase();
        let words: Vec<&str> = short.split('_').filter(|word| word.len() >= 3).collect();
        if words.is_empty() {
            return None;
        }
        // Code before tests, then most shared words, then the shorter name.
        let mut scored: Vec<(usize, bool, &str)> = self
            .by_name
            .iter()
            .filter_map(|(candidate, ids)| {
                let lower = candidate.to_ascii_lowercase();
                let score = words.iter().filter(|word| lower.contains(*word)).count();
                if score == 0 {
                    return None;
                }
                let mut kept = ids
                    .iter()
                    .filter(|&&id| keep(&self.definitions[id].location.file))
                    .peekable();
                kept.peek()?;
                let test = kept.all(|&id| self.definitions[id].test);
                Some((score, test, candidate.as_str()))
            })
            .collect();
        scored.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then(b.0.cmp(&a.0))
                .then(a.2.len().cmp(&b.2.len()))
                .then(a.2.cmp(b.2))
        });
        let near: Vec<&str> = scored.iter().take(5).map(|(_, _, name)| *name).collect();
        (!near.is_empty()).then(|| near.join(", "))
    }

    fn select_all(&self, name: &str) -> Vec<usize> {
        let suffix = format!("::{name}");
        let mut matches: Vec<_> = if name.contains("::") {
            self.definitions
                .iter()
                .enumerate()
                .filter_map(|(id, definition)| {
                    (definition.qualified == name || definition.qualified.ends_with(&suffix))
                        .then_some(id)
                })
                .collect()
        } else {
            self.by_name.get(name).cloned().unwrap_or_default()
        };
        let mut locations = BTreeSet::new();
        matches.retain(|&id| locations.insert(&self.definitions[id].location));
        matches
    }

    pub fn at(&self, location: &Location) -> Vec<usize> {
        let mut ids: Vec<_> = self
            .by_file
            .get(&location.file)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&id| {
                let span = &self.definitions[id].location;
                span.start <= location.end && span.end >= location.start
            })
            .collect();
        // Innermost first. A function that spans its whole file wins the tie
        // with the file or module that holds it.
        ids.sort_by_key(|&id| {
            let definition = &self.definitions[id];
            let span = &definition.location;
            (
                span.end - span.start,
                matches!(definition.kind.as_str(), "file" | "module"),
                span.start,
                id,
            )
        });
        ids
    }

    /// HTTP routes and their handlers. Route names start with `/`, so they never
    /// collide with symbol or file names.
    pub fn routes(&self) -> impl Iterator<Item = (&str, usize)> {
        self.by_name
            .iter()
            .filter(|(name, _)| name.starts_with('/'))
            .flat_map(|(name, ids)| ids.iter().map(move |&id| (name.as_str(), id)))
    }

    pub fn incoming(&self, id: usize) -> impl Iterator<Item = &Edge> {
        self.incoming[id].iter().map(|&edge| &self.edges[edge])
    }

    pub fn outgoing(&self, id: usize) -> impl Iterator<Item = &Edge> {
        self.outgoing[id].iter().map(|&edge| &self.edges[edge])
    }

    /// Shortest link chain between `start` and `end`, preferring paths with fewer
    /// inferred (`possible`) links before minimizing hop count so exact calls are
    /// never bypassed by a shorter guessed link.
    pub fn path(&self, start: usize, end: usize) -> Option<Vec<(&Edge, bool)>> {
        let mut best = BTreeMap::from([(start, (0usize, 0usize))]);
        let mut previous = BTreeMap::<usize, Option<(usize, usize, bool)>>::from([(start, None)]);
        let mut heap = BinaryHeap::from([Reverse((0usize, 0usize, start))]);
        while let Some(Reverse((inferred, hops, node))) = heap.pop() {
            if best.get(&node).is_some_and(|&cost| cost < (inferred, hops)) {
                continue;
            }
            if node == end {
                let mut route = Vec::new();
                let mut current = node;
                while let Some((parent, edge, reverse)) = previous[&current] {
                    route.push((&self.edges[edge], reverse));
                    current = parent;
                }
                route.reverse();
                return Some(route);
            }
            let adjacent = self.outgoing[node]
                .iter()
                .map(|&id| (self.edges[id].to, id, false))
                .chain(
                    self.incoming[node]
                        .iter()
                        .filter_map(|&id| Some((self.edges[id].from?, id, true))),
                );
            for (target, edge, reverse) in adjacent {
                let next_cost = (inferred + usize::from(self.edges[edge].inferred), hops + 1);
                if best.get(&target).is_none_or(|&cost| next_cost < cost) {
                    best.insert(target, next_cost);
                    previous.insert(target, Some((node, edge, reverse)));
                    heap.push(Reverse((next_cost.0, next_cost.1, target)));
                }
            }
        }
        None
    }

    pub fn related_tests(&self, id: usize, limit: usize) -> Vec<(usize, usize, bool)> {
        self.related_tests_where(id, limit, |_| true)
    }

    /// [`Index::related_tests`] through callers in files `keep` accepts only.
    pub fn related_tests_where(
        &self,
        id: usize,
        limit: usize,
        keep: impl Fn(&str) -> bool,
    ) -> Vec<(usize, usize, bool)> {
        if limit == 0 || id >= self.definitions.len() {
            return Vec::new();
        }
        if let Some(module) = self.rust_module_info(id, &keep) {
            let mut seeds = Vec::with_capacity(module.members.len() + 1);
            let mut direct_tests = Vec::new();
            seeds.push(id);
            for member in module.members {
                if self.definitions[member].test {
                    direct_tests.push(member);
                } else {
                    seeds.push(member);
                }
            }
            return self.related_tests_from_seeds_where(
                &seeds,
                &direct_tests,
                &HashSet::new(),
                limit,
                keep,
            );
        }
        self.related_tests_from_seeds_where(&[id], &[], &HashSet::new(), limit, keep)
    }

    /// Resolves a file-backed Rust `mod foo;` declaration to its primary
    /// backing file, all indexed submodule files, and all member definitions
    /// accepted by `keep`. Inline `mod foo { ... }` blocks and non-Rust
    /// modules return `None`.
    pub(crate) fn rust_module_info(
        &self,
        id: usize,
        keep: impl Fn(&str) -> bool,
    ) -> Option<RustModuleInfo> {
        let def = self.definitions.get(id)?;
        if def.kind != "module" || !is_rust(&def.location.file) {
            return None;
        }
        let decl_file = def.location.file.as_str();
        let prefix = format!("{}::", def.qualified);

        // Inline `mod foo { ... }` blocks define their members in the same
        // file inside the module's span; keep their normal query behavior.
        if let Some(same_file_defs) = self.by_file.get(decl_file)
            && same_file_defs.iter().copied().any(|other_id| {
                if other_id == id {
                    return false;
                }
                let other = &self.definitions[other_id];
                other.location.start >= def.location.start
                    && other.location.end <= def.location.end
                    && other.qualified.starts_with(&prefix)
            })
        {
            return None;
        }

        let mod_name = def.qualified.rsplit("::").next()?;
        let decl_path = Path::new(decl_file);
        let decl_dir = decl_path.parent().unwrap_or(Path::new(""));
        let decl_name = decl_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let decl_stem = decl_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

        let mut members = Vec::new();
        let mut files = BTreeSet::new();
        for (cand_id, cand) in self.definitions.iter().enumerate() {
            if cand_id == id || cand.location.file == decl_file {
                continue;
            }
            if cand.qualified.starts_with(&prefix) && keep(&cand.location.file) {
                members.push(cand_id);
                files.insert(cand.location.file.clone());
            }
        }

        let is_root_like = matches!(decl_name, "lib.rs" | "main.rs" | "mod.rs");
        let primary_candidates = if is_root_like {
            vec![
                decl_dir.join(format!("{mod_name}.rs")),
                decl_dir.join(mod_name).join("mod.rs"),
            ]
        } else {
            vec![
                decl_dir.join(decl_stem).join(format!("{mod_name}.rs")),
                decl_dir.join(decl_stem).join(mod_name).join("mod.rs"),
            ]
        };
        let fallback_candidates = if is_root_like {
            Vec::new()
        } else {
            vec![
                decl_dir.join(format!("{mod_name}.rs")),
                decl_dir.join(mod_name).join("mod.rs"),
            ]
        };

        let mut root_file = primary_candidates
            .iter()
            .filter_map(|path| normalize(path))
            .find(|cand| {
                cand != decl_file
                    && self.files.contains_key(cand)
                    && keep(cand)
                    && (files.contains(cand) || self.by_file.get(cand).is_none_or(Vec::is_empty))
            });
        if root_file.is_none() {
            root_file = fallback_candidates
                .iter()
                .filter_map(|path| normalize(path))
                .find(|cand| cand != decl_file && files.contains(cand));
        }
        if root_file.is_none() && !files.is_empty() {
            // `#[path = "..."] mod foo;` or non-standard layout already
            // resolved by `source_units`: prefer a file with direct members.
            let mut direct_files = BTreeSet::new();
            for &member_id in &members {
                let member = &self.definitions[member_id];
                if member
                    .qualified
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains("::"))
                {
                    direct_files.insert(member.location.file.as_str());
                }
            }
            root_file = direct_files
                .iter()
                .copied()
                .min_by_key(|file| (file.matches('/').count(), file.len(), *file))
                .or_else(|| {
                    files
                        .iter()
                        .map(String::as_str)
                        .min_by_key(|file| (file.matches('/').count(), file.len(), *file))
                })
                .map(str::to_owned);
        }

        let root_file = root_file?;
        files.insert(root_file.clone());
        Some(RustModuleInfo {
            root_file,
            files,
            members,
        })
    }

    /// Direct members scoped under `type_id` in the same file (e.g. inherent
    /// methods `StickyCache::commit`, trait methods `Describe::describe`, or
    /// class constructors/methods `OrderService::create`).
    pub(crate) fn owned_type_members(&self, type_id: usize) -> Vec<usize> {
        let def = &self.definitions[type_id];
        let prefix = format!("{}::", def.qualified);
        let Some(file_defs) = self.by_file.get(&def.location.file) else {
            return Vec::new();
        };
        file_defs
            .iter()
            .copied()
            .filter(|&member_id| {
                member_id != type_id
                    && self.definitions[member_id]
                        .qualified
                        .strip_prefix(&prefix)
                        .is_some_and(|rest| !rest.contains("::"))
            })
            .collect()
    }

    /// Bounded shortest-hop reverse-caller search from `seeds`, returning up
    /// to `limit` `(test_id, hops, inferred)` tuples ordered deterministically
    /// by shortest hop count, then certain links before inferred links, then
    /// definition order.
    ///
    /// Type-like seeds (`struct`, `enum`, `trait`, `class`, `interface`,
    /// `type`, etc.) also expand direct `Kind::Reference` edges from tests and
    /// callables at hop 0 and seed their owned callable methods at hop 0.
    pub(crate) fn related_tests_from_seeds_where(
        &self,
        seeds: &[usize],
        direct_tests: &[usize],
        skip_tests: &HashSet<usize>,
        limit: usize,
        keep: impl Fn(&str) -> bool,
    ) -> Vec<(usize, usize, bool)> {
        if limit == 0 || (seeds.is_empty() && direct_tests.is_empty()) {
            return Vec::new();
        }
        // Priority queue ordered by `(hops, inferred, !is_test, node_id)`:
        // - Shortest hop count always wins.
        // - At equal hops, certain (`false`) beats inferred (`true`), so an
        //   earlier inferred edge never shadows a certain path of equal length.
        // - At equal `(hops, inferred)`, test definitions pop before non-test
        //   callers so direct tests are never starved by mega-hub fan-in.
        // - Tie-breaking by `node_id` keeps results strictly deterministic.
        let mut best = HashMap::<usize, (usize, bool)>::new();
        let mut heap = BinaryHeap::<Reverse<(usize, bool, bool, usize)>>::new();
        let mut type_seeds = HashSet::<usize>::new();
        let mut bridged_types = HashSet::<usize>::new();

        let push = |best: &mut HashMap<usize, (usize, bool)>,
                    heap: &mut BinaryHeap<Reverse<(usize, bool, bool, usize)>>,
                    node: usize,
                    hops: usize,
                    inferred: bool| {
            let cost = (hops, inferred);
            if best.get(&node).is_some_and(|&prev| prev <= cost) {
                return;
            }
            best.insert(node, cost);
            let not_test = !self.definitions[node].test;
            heap.push(Reverse((hops, inferred, not_test, node)));
        };

        for &test_id in direct_tests {
            if test_id < self.definitions.len() && keep(&self.definitions[test_id].location.file) {
                push(&mut best, &mut heap, test_id, 1, false);
            }
        }
        for &seed in seeds {
            if seed >= self.definitions.len() {
                continue;
            }
            push(&mut best, &mut heap, seed, 0, false);
            if is_type_like(&self.definitions[seed].kind) {
                type_seeds.insert(seed);
                for member in self.owned_type_members(seed) {
                    let def = &self.definitions[member];
                    if !keep(&def.location.file) {
                        continue;
                    }
                    if def.test {
                        push(&mut best, &mut heap, member, 1, false);
                    } else if is_callable_kind(&def.kind) {
                        push(&mut best, &mut heap, member, 0, false);
                    }
                }
            }
        }

        let mut tests = Vec::new();
        let mut expanded = 0usize;
        while let Some(Reverse((hops, inferred, _, node))) = heap.pop() {
            if best.get(&node).is_some_and(|&cost| cost < (hops, inferred)) {
                continue;
            }
            if hops > 0 && self.definitions[node].test && !skip_tests.contains(&node) {
                tests.push((node, hops, inferred));
                if tests.len() >= limit {
                    break;
                }
            }
            if hops >= MAX_RELATED_TEST_HOPS || expanded >= MAX_RELATED_TEST_VISITED {
                continue;
            }
            expanded += 1;
            // External-trait `impl` bridge: when reverse-BFS reaches a method in
            // `impl ExternalTrait for LocalType` (never an inherent method!),
            // bridge to `LocalType` so its direct construction/reference sites
            // continue into the tests exercising `LocalType`.
            if let Some(&target_type) = self.external_trait_impls.get(&node)
                && target_type < self.definitions.len()
                && keep(&self.definitions[target_type].location.file)
            {
                bridged_types.insert(target_type);
                push(&mut best, &mut heap, target_type, hops + 1, true);
            }
            if let Some(impl_id) = self.c_cpp_impl_of(node)
                && keep(&self.definitions[impl_id].location.file)
            {
                push(&mut best, &mut heap, impl_id, hops + 1, inferred);
            }
            let node_def = &self.definitions[node];
            let allow_type_ref = type_seeds.contains(&node) || bridged_types.contains(&node);
            let in_schema = self.is_schema_file(&node_def.location.file) && node_def.kind != "file";
            for edge in self.incoming(node) {
                let edge_ok = is_call(edge.kind)
                    || edge.kind == Kind::Route
                    || (in_schema && matches!(edge.kind, Kind::Data | Kind::Reference))
                    || (allow_type_ref && edge.kind == Kind::Reference);
                if !edge_ok {
                    continue;
                }
                let Some(from) = edge.from else {
                    continue;
                };
                let from_def = &self.definitions[from];
                if !keep(&from_def.location.file) {
                    continue;
                }
                if !is_call(edge.kind) {
                    let from_schema =
                        self.is_schema_file(&from_def.location.file) && from_def.kind != "file";
                    let schema_to_code_type = in_schema
                        && !from_schema
                        && (is_type_like(&from_def.kind)
                            || matches!(
                                from_def.kind.as_str(),
                                "constant" | "static" | "variable"
                            ));
                    if !(from_def.test
                        || is_callable_kind(&from_def.kind)
                        || (in_schema && from_schema)
                        || schema_to_code_type)
                    {
                        continue;
                    }
                    if schema_to_code_type {
                        type_seeds.insert(from);
                        if is_type_like(&from_def.kind) {
                            for member in self.owned_type_members(from) {
                                let mdef = &self.definitions[member];
                                if !keep(&mdef.location.file) {
                                    continue;
                                }
                                if mdef.test || is_callable_kind(&mdef.kind) {
                                    push(
                                        &mut best,
                                        &mut heap,
                                        member,
                                        hops + 1,
                                        inferred || edge.inferred,
                                    );
                                }
                            }
                        }
                    }
                }
                push(
                    &mut best,
                    &mut heap,
                    from,
                    hops + 1,
                    inferred || edge.inferred,
                );
            }
        }
        tests
    }
}

/// Resolved backing files and member definitions for a file-backed Rust
/// `mod foo;` declaration.
pub(crate) struct RustModuleInfo {
    pub(crate) root_file: String,
    pub(crate) files: BTreeSet<String>,
    pub(crate) members: Vec<usize>,
}

/// Maximum reverse-call hops followed when searching for related tests.
const MAX_RELATED_TEST_HOPS: usize = 16;

/// Maximum graph nodes expanded during a single related-test search so
/// mega-hubs stay bounded and fast even at deeper hop limits.
const MAX_RELATED_TEST_VISITED: usize = 4_096;

/// Whether a definition kind represents a type or trait whose tests may
/// reference it directly or call its owned methods/constructors.
pub(crate) fn is_type_like(kind: &str) -> bool {
    matches!(
        kind,
        "struct"
            | "enum"
            | "union"
            | "trait"
            | "trait alias"
            | "type"
            | "associated type"
            | "class"
            | "interface"
            | "record"
            | "protocol"
            | "actor"
            | "object"
            | "mixin"
            | "service"
            | "message"
            | "model"
            | "input"
            | "view"
            | "scalar"
            | "schema"
            | "channel"
    )
}

/// Whether a definition kind represents a callable symbol that reverse-call
/// test reachability can traverse through.
fn is_callable_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function"
            | "method"
            | "constructor"
            | "macro"
            | "procedure"
            | "rpc"
            | "query"
            | "mutation"
            | "subscription"
            | "endpoint"
            | "operation"
    )
}

fn looks_like_test_file(file: &str) -> bool {
    let norm = file.replace('\\', "/");
    let name = norm.rsplit('/').next().unwrap_or(norm.as_str());
    norm.split('/').rev().skip(1).any(|part| {
        matches!(
            part,
            "test" | "tests" | "__tests__" | "spec" | "specs" | "e2e"
        )
    }) || name.starts_with("test_")
        || name.contains(".test.")
        || name.contains("_test.")
        || name.contains(".spec.")
        || name.ends_with("_tests.rs")
}

fn is_generic_openapi_schema_name(name: &str) -> bool {
    name.len() < 3
        || matches!(
            name,
            "Error"
                | "Errors"
                | "Response"
                | "Request"
                | "Result"
                | "Object"
                | "Value"
                | "Type"
                | "Data"
                | "Meta"
                | "Config"
                | "Options"
                | "Params"
                | "Query"
                | "Body"
                | "Header"
                | "Headers"
                | "Payload"
                | "Item"
                | "Items"
                | "List"
                | "Page"
                | "Map"
                | "Set"
                | "Status"
                | "State"
                | "Message"
                | "Event"
                | "Node"
                | "Edge"
                | "Link"
                | "File"
                | "Path"
                | "Date"
                | "Time"
                | "Duration"
                | "Uuid"
                | "Url"
                | "Uri"
                | "String"
                | "Number"
                | "Boolean"
                | "Integer"
                | "Array"
                | "Null"
                | "Void"
                | "Any"
                | "Unknown"
                | "Never"
        )
}

fn is_generic_openapi_op_name(name: &str) -> bool {
    name.len() < 4
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "get"
                | "post"
                | "put"
                | "patch"
                | "delete"
                | "head"
                | "options"
                | "list"
                | "create"
                | "update"
                | "remove"
                | "show"
                | "index"
                | "read"
                | "write"
                | "send"
                | "call"
                | "run"
                | "init"
                | "main"
                | "test"
                | "ping"
                | "health"
                | "status"
                | "info"
                | "search"
                | "query"
                | "fetch"
                | "load"
                | "save"
                | "open"
                | "close"
                | "start"
                | "stop"
                | "reset"
                | "clear"
                | "check"
                | "parse"
                | "build"
                | "format"
                | "render"
                | "handle"
                | "process"
                | "execute"
        )
}

fn is_generic_asyncapi_op_name(name: &str) -> bool {
    is_generic_openapi_op_name(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "publish"
                | "subscribe"
                | "receive"
                | "emit"
                | "consume"
                | "produce"
                | "notify"
                | "dispatch"
                | "broadcast"
                | "enqueue"
                | "dequeue"
                | "listen"
                | "handler"
                | "on_event"
                | "onevent"
                | "on_message"
                | "onmessage"
        )
}

fn is_generic_asyncapi_channel_name(compact: &str) -> bool {
    matches!(
        compact,
        "events"
            | "orders"
            | "messages"
            | "message"
            | "event"
            | "health"
            | "status"
            | "default"
            | "errors"
            | "error"
            | "system"
            | "notify"
            | "notifications"
            | "alerts"
            | "topics"
            | "queues"
            | "stream"
            | "public"
            | "global"
            | "internal"
            | "metrics"
            | "logging"
            | "channel"
            | "channels"
    )
}

/// Normalizes an AsyncAPI channel name or address (e.g. `orders.created`,
/// `user/signedup`, `billing/{tenant}/invoices`, `userSignedup`) into a
/// compact ASCII identifier for ambiguity-safe cross-language matching.
/// Single generic lowercase words return `None` to avoid false matches.
fn compact_topic_ident(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut in_param = false;
    let mut sep_count = 0usize;
    let mut has_upper = false;
    let mut has_lower = false;
    let mut prev_alnum = false;
    for b in raw.bytes() {
        match b {
            b'{' => {
                in_param = true;
                if prev_alnum {
                    sep_count += 1;
                    prev_alnum = false;
                }
            }
            b'}' => in_param = false,
            _ if in_param => {}
            b if b.is_ascii_alphanumeric() => {
                if b.is_ascii_uppercase() {
                    has_upper = true;
                } else if b.is_ascii_lowercase() {
                    has_lower = true;
                }
                out.push(b.to_ascii_lowercase() as char);
                prev_alnum = true;
            }
            b'.' | b'/' | b'-' | b'_' | b':' => {
                if prev_alnum {
                    sep_count += 1;
                    prev_alnum = false;
                }
            }
            _ => {}
        }
    }
    if out.len() < 6 || is_generic_asyncapi_channel_name(&out) {
        return None;
    }
    let is_compound = sep_count > 0 || (has_upper && has_lower);
    (is_compound || out.len() >= 10).then_some(out)
}

fn compact_ident_ascii(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte != b'_' {
            out.push(byte.to_ascii_lowercase() as char);
        }
    }
    out
}

fn is_prisma_delegate_method(method: &str) -> bool {
    matches!(
        method,
        "findUnique"
            | "findUniqueOrThrow"
            | "findFirst"
            | "findFirstOrThrow"
            | "findMany"
            | "create"
            | "createMany"
            | "createManyAndReturn"
            | "update"
            | "updateMany"
            | "upsert"
            | "delete"
            | "deleteMany"
            | "count"
            | "aggregate"
            | "groupBy"
    )
}

fn singular_compact_variants(compact: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(stem) = compact.strip_suffix("ies")
        && stem.len() >= 2
    {
        out.push(format!("{stem}y"));
    } else if compact.ends_with("sses")
        || compact.ends_with("shes")
        || compact.ends_with("ches")
        || compact.ends_with("xes")
        || compact.ends_with("zes")
    {
        if compact.len() >= 5 {
            out.push(compact[..compact.len() - 2].to_owned());
        }
    } else if let Some(stem) = compact.strip_suffix('s')
        && !stem.ends_with('s')
        && stem.len() >= 3
    {
        out.push(stem.to_owned());
        if let Some(es_stem) = compact.strip_suffix("ses")
            && es_stem.len() >= 3
        {
            out.push(format!("{es_stem}s"));
        }
    }
    out
}

fn resolve_route_target(
    by_method: &BTreeMap<(Option<HttpMethod>, String), Vec<usize>>,
    by_path: &BTreeMap<String, Vec<usize>>,
    method: Option<HttpMethod>,
    path: &str,
) -> Option<usize> {
    if method.is_some() {
        if let Some(ids) = by_method.get(&(method, path.to_owned())) {
            return only(Some(ids));
        }
        if let Some(ids) = by_method.get(&(None, path.to_owned())) {
            return only(Some(ids));
        }
    } else {
        if let Some(ids) = by_method.get(&(None, path.to_owned())) {
            return only(Some(ids));
        }
        if let Some(ids) = by_path.get(path) {
            return only(Some(ids));
        }
    }

    let req_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if req_segs.is_empty() {
        return None;
    }
    let match_templates = |want_method: Option<Option<HttpMethod>>| -> Option<usize> {
        let mut best_literals = 0usize;
        let mut matched = Vec::<usize>::new();
        for ((cand_method, template), ids) in by_method {
            if let Some(wm) = want_method
                && *cand_method != wm
            {
                continue;
            }
            if !template.contains(":param") {
                continue;
            }
            let mut tpl_count = 0usize;
            let mut literals = 0usize;
            let mut ok = true;
            for seg in template.split('/').filter(|s| !s.is_empty()) {
                let Some(&req) = req_segs.get(tpl_count) else {
                    ok = false;
                    break;
                };
                if seg == ":param" {
                    // Matches any non-empty concrete segment.
                } else if seg == req {
                    literals += 1;
                } else {
                    ok = false;
                    break;
                }
                tpl_count += 1;
            }
            if !ok || tpl_count != req_segs.len() || literals == 0 {
                continue;
            }
            if literals > best_literals {
                best_literals = literals;
                matched.clear();
                matched.extend(ids.iter().copied());
            } else if literals == best_literals {
                matched.extend(ids.iter().copied());
            }
        }
        unique(matched.into_iter())
    };
    if method.is_some() {
        match_templates(Some(method)).or_else(|| match_templates(Some(None)))
    } else {
        match_templates(Some(None)).or_else(|| match_templates(None))
    }
}

#[derive(Default)]
struct IdlSymbols<'a> {
    top_by_name: BTreeMap<&'a str, Vec<usize>>,
    member_by_owner: BTreeMap<(&'a str, &'a str), Vec<usize>>,
    member_by_owner_ci: BTreeMap<(&'a str, String), Vec<usize>>,
    prisma_models: Vec<usize>,
    prisma_tables: BTreeMap<String, Vec<usize>>,
    prisma_tables_compact: BTreeMap<String, Vec<usize>>,
    prisma_mapped_tables: Vec<(usize, &'a str, &'a str, usize)>,
    openapi_schemas: BTreeMap<&'a str, Vec<usize>>,
    openapi_ops: BTreeMap<&'a str, Vec<usize>>,
    openapi_ops_compact: BTreeMap<String, Vec<usize>>,
    openapi_routes_by_method: BTreeMap<(Option<HttpMethod>, String), Vec<usize>>,
    openapi_routes_by_path: BTreeMap<String, Vec<usize>>,
    proto_routes_by_method: BTreeMap<(Option<HttpMethod>, String), Vec<usize>>,
    proto_routes_by_path: BTreeMap<String, Vec<usize>>,
    asyncapi_schemas: BTreeMap<&'a str, Vec<usize>>,
    asyncapi_messages: BTreeMap<&'a str, Vec<usize>>,
    asyncapi_ops: BTreeMap<&'a str, Vec<usize>>,
    asyncapi_ops_compact: BTreeMap<String, Vec<usize>>,
    asyncapi_channels: BTreeMap<&'a str, Vec<usize>>,
    asyncapi_channels_compact: BTreeMap<String, Vec<usize>>,
}

impl<'a> IdlSymbols<'a> {
    fn is_empty(&self) -> bool {
        self.top_by_name.is_empty()
            && self.member_by_owner.is_empty()
            && self.prisma_mapped_tables.is_empty()
            && self.openapi_ops.is_empty()
            && self.openapi_routes_by_path.is_empty()
            && self.proto_routes_by_path.is_empty()
            && self.asyncapi_ops.is_empty()
            && self.asyncapi_channels.is_empty()
    }

    fn has_openapi(&self) -> bool {
        !self.openapi_routes_by_path.is_empty()
            || !self.openapi_schemas.is_empty()
            || !self.openapi_ops.is_empty()
    }

    fn has_idl_routes(&self) -> bool {
        !self.openapi_routes_by_path.is_empty() || !self.proto_routes_by_path.is_empty()
    }

    fn has_asyncapi(&self) -> bool {
        !self.asyncapi_schemas.is_empty()
            || !self.asyncapi_messages.is_empty()
            || !self.asyncapi_ops.is_empty()
            || !self.asyncapi_channels.is_empty()
    }

    fn resolve_openapi_route(&self, method: Option<HttpMethod>, path: &str) -> Option<usize> {
        resolve_route_target(
            &self.openapi_routes_by_method,
            &self.openapi_routes_by_path,
            method,
            path,
        )
    }

    fn resolve_proto_route(&self, method: Option<HttpMethod>, path: &str) -> Option<usize> {
        resolve_route_target(
            &self.proto_routes_by_method,
            &self.proto_routes_by_path,
            method,
            path,
        )
    }

    fn resolve_idl_routes(&self, method: Option<HttpMethod>, path: &str) -> [Option<usize>; 2] {
        [
            self.resolve_openapi_route(method, path),
            self.resolve_proto_route(method, path),
        ]
    }

    fn resolve_channel(&self, name: &str) -> Option<(usize, bool)> {
        if self.asyncapi_channels.is_empty() && self.asyncapi_channels_compact.is_empty() {
            return None;
        }
        let is_topic_like =
            name.contains(['.', '/', '-', ':']) || compact_topic_ident(name).is_some();
        if !is_topic_like {
            return None;
        }
        only(self.asyncapi_channels.get(name))
            .or_else(|| {
                let compact = compact_topic_ident(name)?;
                only(self.asyncapi_channels_compact.get(&compact))
            })
            .map(|id| (id, true))
    }

    fn resolve_operation(&self, name: &str) -> Option<(usize, bool)> {
        if !self.openapi_ops.is_empty() && !is_generic_openapi_op_name(name) {
            if let Some(id) = only(self.openapi_ops.get(name)) {
                return Some((id, true));
            }
            let compact = compact_ident_ascii(name);
            if compact.len() >= 5
                && let Some(id) = only(self.openapi_ops_compact.get(&compact))
            {
                return Some((id, true));
            }
        }
        if !self.asyncapi_ops.is_empty() && !is_generic_asyncapi_op_name(name) {
            if let Some(id) = only(self.asyncapi_ops.get(name)) {
                return Some((id, true));
            }
            let compact = compact_ident_ascii(name);
            if compact.len() >= 5
                && let Some(id) = only(self.asyncapi_ops_compact.get(&compact))
            {
                return Some((id, true));
            }
        }
        None
    }

    fn resolve_type(&self, name: &str) -> Option<(usize, bool)> {
        if !name.bytes().next().is_some_and(|b| b.is_ascii_uppercase()) {
            return None;
        }
        if matches!(name, "Query" | "Mutation" | "Subscription") {
            return None;
        }
        only(self.top_by_name.get(name))
            .or_else(|| {
                // When an AsyncAPI spec defines both a message and a schema with
                // the same name (e.g. `OrderCreated`), prefer the unique schema if
                // all colliding top-level symbols belong to that AsyncAPI pair.
                if is_generic_openapi_schema_name(name) {
                    return None;
                }
                let schema_id = only(self.asyncapi_schemas.get(name))?;
                let top_ids = self.top_by_name.get(name)?;
                let msg_ids = self.asyncapi_messages.get(name);
                let all_asyncapi_pair = top_ids
                    .iter()
                    .all(|&id| id == schema_id || msg_ids.is_some_and(|m| m.contains(&id)));
                all_asyncapi_pair.then_some(schema_id)
            })
            .map(|id| (id, true))
    }

    fn resolve_member(&self, owner: &str, member: &str) -> Option<(usize, bool)> {
        if let Some(delegate) = owner.strip_prefix("PrismaClient.")
            && is_prisma_delegate_method(member)
        {
            return self.resolve_prisma_table(delegate);
        }
        let seg = owner.rsplit(['.', ':']).next().unwrap_or(owner);
        const SUFFIXES: &[&str] = &[
            "BlockingStub",
            "FutureStub",
            "PromiseClient",
            "GrpcClient",
            "Resolvers",
            "Resolver",
            "Client",
            "Server",
            "Stub",
        ];
        if let Some(id) = only(self.member_by_owner.get(&(seg, member))) {
            return Some((id, true));
        }
        for suffix in SUFFIXES {
            if let Some(base) = seg.strip_suffix(suffix)
                && !base.is_empty()
                && let Some(id) = only(self.member_by_owner.get(&(base, member)))
            {
                return Some((id, true));
            }
        }
        let compact = compact_ident_ascii(member);
        if let Some(id) = only(self.member_by_owner_ci.get(&(seg, compact.clone()))) {
            return Some((id, true));
        }
        for suffix in SUFFIXES {
            if let Some(base) = seg.strip_suffix(suffix)
                && !base.is_empty()
                && let Some(id) = only(self.member_by_owner_ci.get(&(base, compact.clone())))
            {
                return Some((id, true));
            }
        }
        None
    }

    fn resolve_prisma_table(&self, name: &str) -> Option<(usize, bool)> {
        let full_lower = name.to_ascii_lowercase();
        let short = name.rsplit_once('.').map_or(name, |(_, s)| s);
        let lower = short.to_ascii_lowercase();
        let compact = compact_ident_ascii(short);
        only(self.prisma_tables.get(&full_lower))
            .or_else(|| only(self.prisma_tables.get(&lower)))
            .or_else(|| only(self.prisma_tables_compact.get(&compact)))
            .or_else(|| {
                let mut hits = Vec::new();
                for variant in singular_compact_variants(&compact) {
                    if let Some(ids) = self.prisma_tables_compact.get(&variant) {
                        hits.extend(ids.iter().copied());
                    }
                }
                unique(hits.into_iter())
            })
            .map(|id| (id, true))
    }
}

fn openapi_import_target<'a>(
    file: &str,
    source: &str,
    units: &BTreeMap<&'a str, (usize, usize, &'a idl_graph::IdlFacts)>,
) -> Option<&'a str> {
    if source.is_empty()
        || source.contains("://")
        || source.starts_with('/')
        || source.starts_with('\\')
        || source.contains('\0')
    {
        return None;
    }
    if source.len() >= 2
        && source.as_bytes()[0].is_ascii_alphabetic()
        && source.as_bytes()[1] == b':'
    {
        return None;
    }
    // Path-traversal-safe resolution strictly within workspace-relative units.
    let resolved = normalize_rel_dir(file, source)?;
    units
        .get_key_value(resolved.as_str())
        .filter(|(_, (_, _, facts))| facts.language == IdlLanguage::OpenApi)
        .map(|(&hit, _)| hit)
}

fn asyncapi_import_target<'a>(
    file: &str,
    source: &str,
    units: &BTreeMap<&'a str, (usize, usize, &'a idl_graph::IdlFacts)>,
) -> Option<&'a str> {
    if source.is_empty()
        || source.contains("://")
        || source.starts_with('/')
        || source.starts_with('\\')
        || source.contains('\0')
    {
        return None;
    }
    if source.len() >= 2
        && source.as_bytes()[0].is_ascii_alphabetic()
        && source.as_bytes()[1] == b':'
    {
        return None;
    }
    // Path-traversal-safe resolution strictly within workspace-relative units.
    // Allow AsyncAPI specs to `$ref` shared AsyncAPI or OpenAPI schema files.
    let resolved = normalize_rel_dir(file, source)?;
    units
        .get_key_value(resolved.as_str())
        .filter(|(_, (_, _, facts))| {
            matches!(facts.language, IdlLanguage::AsyncApi | IdlLanguage::OpenApi)
        })
        .map(|(&hit, _)| hit)
}

fn proto_import_target<'a>(
    file: &str,
    source: &str,
    units: &BTreeMap<&'a str, (usize, usize, &'a idl_graph::IdlFacts)>,
    proto_files: &[&'a str],
) -> Option<&'a str> {
    let norm = source.replace('\\', "/");
    let norm_spec = norm.trim_start_matches("./");
    if norm_spec.is_empty() {
        return None;
    }
    let exact = |path: &str| units.get_key_value(path).map(|(&hit, _)| hit);
    if let Some(hit) = exact(norm_spec) {
        return Some(hit);
    }
    if let Some(parent) = Path::new(file).parent() {
        if let Some(rel) = normalize(&parent.join(source))
            && let Some(hit) = exact(&rel)
        {
            return Some(hit);
        }
        for ancestor in parent.ancestors().skip(1) {
            if let Some(cand) = normalize(&ancestor.join(norm_spec))
                && let Some(hit) = exact(&cand)
            {
                return Some(hit);
            }
        }
    }
    let slash_suffix = format!("/{norm_spec}");
    let mut matches = proto_files.iter().copied().filter(|candidate| {
        let c = if candidate.contains('\\') {
            Cow::Owned(candidate.replace('\\', "/"))
        } else {
            Cow::Borrowed(*candidate)
        };
        c == norm_spec || c.ends_with(&slash_suffix)
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub fn is_call(kind: Kind) -> bool {
    matches!(kind, Kind::Call | Kind::Method)
}

fn parent_dir_key(file: &str) -> Cow<'_, str> {
    let dir = file.rsplit_once(['/', '\\']).map_or("", |(dir, _)| dir);
    if dir.contains('\\') {
        Cow::Owned(dir.replace('\\', "/"))
    } else {
        Cow::Borrowed(dir)
    }
}

fn normalize_rel_dir(file: &str, source: &str) -> Option<String> {
    let parent = parent_dir_key(file);
    let mut parts = Vec::new();
    for part in parent.split('/').chain(source.split(['/', '\\'])) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            normal => parts.push(normal),
        }
    }
    Some(parts.join("/"))
}

fn is_helm_chart_manifest(file: &str) -> bool {
    let name = file.rsplit_once(['/', '\\']).map_or(file, |(_, name)| name);
    name == "Chart.yaml" || name == "Chart.yml"
}

fn eligible_helm_manifests(
    workspace: &Workspace,
    candidates: &BTreeSet<String>,
    max_bytes: u64,
) -> BTreeSet<String> {
    candidates
        .iter()
        .filter(|file| is_helm_chart_manifest(file))
        .filter(|file| {
            let Ok(path) = workspace.source_path(file) else {
                return false;
            };
            let Ok(metadata) = path.metadata() else {
                return false;
            };
            if metadata.len() > max_bytes {
                return false;
            }
            let Ok(bytes) = fs::read(&path) else {
                return false;
            };
            std::str::from_utf8(&bytes).is_ok() && !bytes.contains(&0)
        })
        .cloned()
        .collect()
}

fn only(matches: Option<&Vec<usize>>) -> Option<usize> {
    unique(matches?.iter().copied())
}

/// Maximum barrel / `__init__.py` re-export hops followed during polyglot
/// import resolution, matching Rust's bounded hop policy.
const FOREIGN_REEXPORT_HOPS: u8 = 4;

fn is_python_init(file: &str) -> bool {
    file == "__init__.py" || file.ends_with("/__init__.py") || file.ends_with("\\__init__.py")
}

fn split_namespace_prefix<'a, 'b>(
    qualifier: &'a str,
    ns_files: &'b HashMap<&str, Vec<&'b str>>,
) -> Option<(&'b [&'b str], &'a str)> {
    let mut best: Option<(&'b [&'b str], &'a str, usize)> = None;
    for (idx, ch) in qualifier.char_indices() {
        if ch == '.' {
            let prefix = &qualifier[..idx];
            let rest = &qualifier[idx + 1..];
            if !rest.is_empty()
                && let Some(files) = ns_files.get(prefix)
                && best.is_none_or(|(_, _, len)| prefix.len() > len)
            {
                best = Some((files.as_slice(), rest, prefix.len()));
            }
        }
    }
    best.map(|(files, rest, _)| (files, rest))
}

#[allow(clippy::too_many_arguments)]
fn resolve_foreign_export<'a>(
    target: &'a str,
    name: &str,
    hops: u8,
    visited: &mut HashSet<&'a str>,
    configs: &ProjectConfigs,
    units: &BTreeMap<&'a str, (usize, usize, &'a polyglot::Facts)>,
    by_family: &BTreeMap<Grammar, Vec<&'a str>>,
    out: &mut Vec<usize>,
) {
    if !visited.insert(target) {
        return;
    }
    let Some(&(_, target_origin, target_facts)) = units.get(target) else {
        return;
    };
    let before = out.len();
    for (offset, tag) in target_facts.definitions.iter().enumerate() {
        if tag.name == name && tag.path == tag.name {
            out.push(target_origin + offset);
        }
    }
    if out.len() > before || hops == 0 {
        return;
    }
    let family = target_facts.grammar.family();
    let py_init = family == Grammar::Python && is_python_init(target);
    for imp in &target_facts.imports {
        let can_reexport = match family {
            Grammar::JavaScript => imp.reexport,
            Grammar::Python => py_init && imp.namespace.is_none(),
            Grammar::C => imp.wildcard && is_c_cpp_header(target),
            _ => false,
        };
        if !can_reexport {
            continue;
        }
        let next_name = if let Some(orig) = imp.bindings.get(name) {
            orig.as_str()
        } else if imp.wildcard {
            name
        } else {
            continue;
        };
        if let Some(next_file) = import_target(target, family, &imp.path, configs, units, by_family)
        {
            resolve_foreign_export(
                next_file,
                next_name,
                hops - 1,
                visited,
                configs,
                units,
                by_family,
                out,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_foreign_namespace_export<'a>(
    target: &'a str,
    name: &str,
    hops: u8,
    visited: &mut HashSet<&'a str>,
    configs: &ProjectConfigs,
    units: &BTreeMap<&'a str, (usize, usize, &'a polyglot::Facts)>,
    by_family: &BTreeMap<Grammar, Vec<&'a str>>,
) -> Option<&'a str> {
    if !visited.insert(target) || hops == 0 {
        return None;
    }
    let &(_, _, target_facts) = units.get(target)?;
    let family = target_facts.grammar.family();
    if family != Grammar::JavaScript {
        return None;
    }
    for imp in &target_facts.imports {
        if !imp.reexport {
            continue;
        }
        if imp.namespace.as_deref() == Some(name) {
            return import_target(target, family, &imp.path, configs, units, by_family);
        }
        if imp.wildcard
            && let Some(next_file) =
                import_target(target, family, &imp.path, configs, units, by_family)
            && let Some(found) = resolve_foreign_namespace_export(
                next_file,
                name,
                hops - 1,
                visited,
                configs,
                units,
                by_family,
            )
        {
            return Some(found);
        }
    }
    None
}

fn go_import_package_files<'a>(
    file: &str,
    import_path: &str,
    configs: &ProjectConfigs,
    go_pkg_files: &BTreeMap<String, Vec<&'a str>>,
) -> Option<Vec<&'a str>> {
    let (mod_dir, mod_path) = configs.go_mod_for(file)?;
    let sub = if import_path == mod_path {
        ""
    } else {
        import_path
            .strip_prefix(mod_path)
            .and_then(|rest| rest.strip_prefix('/'))?
    };
    let target_dir = if mod_dir.is_empty() {
        sub.to_owned()
    } else if sub.is_empty() {
        mod_dir.to_owned()
    } else {
        format!("{mod_dir}/{sub}")
    };
    let files = go_pkg_files.get(&target_dir)?;
    (!files.is_empty()).then(|| files.clone())
}

fn python_submodule_target<'a>(
    file: &str,
    import_path: &str,
    name: &str,
    configs: &ProjectConfigs,
    units: &BTreeMap<&'a str, (usize, usize, &polyglot::Facts)>,
    by_family: &BTreeMap<Grammar, Vec<&'a str>>,
) -> Option<&'a str> {
    let combined = if import_path.bytes().all(|b| b == b'.') {
        format!("{import_path}{name}")
    } else {
        format!("{import_path}.{name}")
    };
    import_target(file, Grammar::Python, &combined, configs, units, by_family)
}

fn resolve_js_candidate<'a>(
    candidate: &str,
    units: &BTreeMap<&'a str, (usize, usize, &polyglot::Facts)>,
) -> Option<&'a str> {
    let exact = |path: &str| units.get_key_value(path).map(|(&file, _)| file);
    exact(candidate).or_else(|| {
        let path = Path::new(candidate);
        let has_extension = path.extension().is_some();
        for extension in ["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"] {
            if !has_extension {
                if let Some(file) = exact(path.with_extension(extension).to_str()?) {
                    return Some(file);
                }
                if let Some(file) = exact(path.join(format!("index.{extension}")).to_str()?) {
                    return Some(file);
                }
            } else if matches!(path.extension()?.to_str()?, "js" | "jsx" | "mjs" | "cjs")
                && let Some(file) = exact(path.with_extension(extension).to_str()?)
            {
                return Some(file);
            }
        }
        None
    })
}

fn resolve_js_alias<'a>(
    file: &str,
    source: &str,
    configs: &ProjectConfigs,
    units: &BTreeMap<&'a str, (usize, usize, &polyglot::Facts)>,
) -> Option<&'a str> {
    let (cfg_dir, cfg) = configs.js_config_for(file)?;
    let base_dir = match cfg.base_url.as_deref() {
        Some(base) if !base.is_empty() => Path::new(cfg_dir).join(base),
        _ => PathBuf::from(cfg_dir),
    };
    for (pfx, sfx_opt, targets) in &cfg.paths {
        let matched_mid = match sfx_opt {
            Some(sfx)
                if source.len() >= pfx.len() + sfx.len()
                    && source.starts_with(pfx.as_str())
                    && source.ends_with(sfx.as_str()) =>
            {
                Some(&source[pfx.len()..source.len() - sfx.len()])
            }
            None if source == pfx => Some(""),
            _ => None,
        };
        if let Some(mid) = matched_mid {
            for target in targets {
                let expanded = if sfx_opt.is_some() {
                    target.replacen('*', mid, 1)
                } else {
                    target.clone()
                };
                if let Some(norm) = normalize(&base_dir.join(expanded))
                    && let Some(resolved) = resolve_js_candidate(&norm, units)
                {
                    return Some(resolved);
                }
            }
        }
    }
    if cfg.base_url.is_some()
        && let Some(norm) = normalize(&base_dir.join(source))
        && let Some(resolved) = resolve_js_candidate(&norm, units)
    {
        return Some(resolved);
    }
    None
}

fn import_target<'a>(
    file: &str,
    family: Grammar,
    source: &str,
    configs: &ProjectConfigs,
    units: &BTreeMap<&'a str, (usize, usize, &polyglot::Facts)>,
    by_family: &BTreeMap<Grammar, Vec<&'a str>>,
) -> Option<&'a str> {
    let parent = Path::new(file).parent()?;
    let exact = |path: &str| units.get_key_value(path).map(|(&file, _)| file);
    match family {
        Grammar::JavaScript if source.starts_with('.') => {
            let path = normalize(&parent.join(source))?;
            resolve_js_candidate(&path, units)
        }
        Grammar::JavaScript => resolve_js_alias(file, source, configs, units),
        Grammar::Python => {
            let dots = source.bytes().take_while(|&byte| byte == b'.').count();
            let module = source[dots..].replace('.', "/");
            if dots > 0 {
                let base = parent.ancestors().nth(dots - 1)?.join(&module);
                let base = normalize(&base)?;
                if module.is_empty() {
                    return exact(Path::new(&base).join("__init__.py").to_str()?);
                }
                return exact(&format!("{base}.py"))
                    .or_else(|| exact(&format!("{base}/__init__.py")));
            }
            let simple = format!("{module}.py");
            let package = format!("{module}/__init__.py");
            let mut matches = by_family.get(&family)?.iter().copied().filter(|file| {
                Path::new(file).ends_with(&simple) || Path::new(file).ends_with(&package)
            });
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        }
        Grammar::Ruby => {
            let path = normalize(&parent.join(source))?;
            exact(&path).or_else(|| {
                let with_rb = Path::new(&path).with_extension("rb");
                exact(with_rb.to_str()?)
            })
        }
        // `#include "x.h"` names a path relative to the importing file, workspace
        // root, or a unique workspace header matching the relative path suffix.
        Grammar::C => normalize(&parent.join(source))
            .as_deref()
            .and_then(exact)
            .or_else(|| normalize(Path::new(source)).as_deref().and_then(exact))
            .or_else(|| {
                if !is_c_cpp_header(source) {
                    return None;
                }
                let norm = normalize(Path::new(source))?;
                let mut matches = by_family
                    .get(&Grammar::C)?
                    .iter()
                    .copied()
                    .filter(|cand| is_c_cpp_header(cand) && Path::new(cand).ends_with(&norm));
                let first = matches.next()?;
                matches.next().is_none().then_some(first)
            }),
        // Julia's `include("x.jl")` and Zig's `@import("./x.zig")` name a path
        // relative to the importing file.
        Grammar::Julia | Grammar::Zig => exact(&normalize(&parent.join(source))?),
        Grammar::Hcl if source.starts_with('.') => {
            let dir = normalize_rel_dir(file, source)?;
            let slash_prefix = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            let backslash_prefix =
                (!dir.is_empty()).then(|| format!("{}\\", dir.replace('/', "\\")));
            for preferred in ["main.tf", "main.tofu"] {
                if let Some(target) = exact(&format!("{slash_prefix}{preferred}")) {
                    return Some(target);
                }
                if let Some(ref prefix) = backslash_prefix
                    && let Some(target) = exact(&format!("{prefix}{preferred}"))
                {
                    return Some(target);
                }
            }
            by_family.get(&family)?.iter().copied().find(|candidate| {
                let name = candidate
                    .rsplit_once(['/', '\\'])
                    .map_or(*candidate, |(_, name)| name);
                parent_dir_key(candidate) == dir.as_str()
                    && name.rsplit_once('.').is_some_and(|(stem, ext)| {
                        !stem.is_empty()
                            && (ext.eq_ignore_ascii_case("tf") || ext.eq_ignore_ascii_case("tofu"))
                    })
            })
        }
        _ => None,
    }
}

/// Whether `file` has a C/C++ header extension (`*.h`, `*.hpp`, `*.hh`, `*.hxx`).
pub(crate) fn is_c_cpp_header(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("h")
                || ext.eq_ignore_ascii_case("hpp")
                || ext.eq_ignore_ascii_case("hh")
                || ext.eq_ignore_ascii_case("hxx")
        })
}

/// Whether `file` has a C/C++ implementation extension (`*.c`, `*.cpp`, `*.cc`, `*.cxx`, `*.mm`).
pub(crate) fn is_c_cpp_impl(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("c")
                || ext.eq_ignore_ascii_case("cpp")
                || ext.eq_ignore_ascii_case("cc")
                || ext.eq_ignore_ascii_case("cxx")
                || ext.eq_ignore_ascii_case("mm")
        })
}

/// Whether a C/C++ free-function header prefix (before `(`) contains the
/// `static` internal-linkage storage class outside comments.
fn has_static_storage_class(sig: &str) -> bool {
    let before_params = sig.split('(').next().unwrap_or(sig);
    let bytes = before_params.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                let done = bytes[i] == q;
                i += 1;
                if done {
                    break;
                }
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if &bytes[start..i] == b"static" {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn cpp_ns_exact(ns: &str) -> String {
    ns.split("::")
        .map(|seg| seg.strip_prefix("inline ").unwrap_or(seg))
        .collect::<Vec<_>>()
        .join("::")
}

fn cpp_ns_elided_inline(ns: &str) -> Option<String> {
    if !ns.contains("inline ") {
        return None;
    }
    let kept: Vec<&str> = ns
        .split("::")
        .filter(|seg| !seg.starts_with("inline "))
        .collect();
    Some(kept.join("::"))
}

/// Header callables by file, then by canonical scoped name: `(definition id,
/// kind, declared inside a namespace)`.
type HeaderCallables<'a> = HashMap<&'a str, HashMap<String, Vec<(usize, &'a str, bool)>>>;

/// Scans a C/C++ source file for enclosing `namespace` scopes and internal-linkage
/// `static` free functions in implementation files, returning a sparse map from
/// `defs` index to namespace prefix (`"ns"`, `"a::b"`, `"a::inline v1"`) or
/// internal-linkage sentinel (`"::<anon>"`, `"::<static>"`).
fn extract_cpp_namespaces(
    text: &str,
    defs: &[polyglot::Definition],
    is_impl: bool,
) -> BTreeMap<usize, String> {
    if defs.is_empty() {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::<usize, String>::new();
    if is_impl {
        for (idx, def) in defs.iter().enumerate() {
            if def.kind == "function" && def.path == def.name {
                let start = def.signature_start.min(text.len());
                let end = def.header_end.min(text.len());
                if start < end
                    && text.is_char_boundary(start)
                    && text.is_char_boundary(end)
                    && has_static_storage_class(&text[start..end])
                {
                    out.insert(idx, "::<static>".to_owned());
                }
            }
        }
    }
    if !text.contains("namespace") {
        return out;
    }

    enum CppScope {
        Namespace(Vec<(bool, String)>),
        AnonNamespace,
        Other,
    }

    let mut sorted_defs: Vec<(usize, usize)> = defs
        .iter()
        .enumerate()
        .map(|(idx, def)| (idx, def.signature_start))
        .collect();
    sorted_defs.sort_unstable_by_key(|&(idx, start)| (start, idx));

    let flush_defs =
        |pos: usize, cursor: &mut usize, stack: &[CppScope], out: &mut BTreeMap<usize, String>| {
            while *cursor < sorted_defs.len() && sorted_defs[*cursor].1 <= pos {
                let def_idx = sorted_defs[*cursor].0;
                *cursor += 1;
                if out.contains_key(&def_idx) {
                    continue;
                }
                if stack.iter().any(|s| matches!(s, CppScope::AnonNamespace)) {
                    out.insert(def_idx, "::<anon>".to_owned());
                } else {
                    let mut ns = String::new();
                    for scope in stack {
                        if let CppScope::Namespace(parts) = scope {
                            for (is_inline, part) in parts {
                                if !ns.is_empty() {
                                    ns.push_str("::");
                                }
                                if *is_inline {
                                    ns.push_str("inline ");
                                }
                                ns.push_str(part);
                            }
                        }
                    }
                    if !ns.is_empty() {
                        out.insert(def_idx, ns);
                    }
                }
            }
        };

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut cursor = 0usize;
    let mut at_line_start = true;
    let mut prev_using = false;
    let mut prev_inline = false;
    let mut pending_ns: Option<(bool, Vec<(bool, String)>)> = None;
    let mut stack = Vec::<CppScope>::new();

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            at_line_start = true;
            i += 1;
            continue;
        }
        if matches!(b, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
            i += 1;
            continue;
        }

        flush_defs(i, &mut cursor, &stack, &mut out);

        // Preprocessor directive line (with `\` line continuations).
        if at_line_start && b == b'#' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        i += 2;
                        continue;
                    }
                    if bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n') {
                        i += 3;
                        continue;
                    }
                }
                if bytes[i] == b'\n' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            at_line_start = true;
            continue;
        }

        // Line comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            at_line_start = false;
            continue;
        }

        // String or char literal.
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                let done = bytes[i] == q;
                i += 1;
                if done {
                    break;
                }
            }
            pending_ns = None;
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        // Numeric literal (including C++14 `1'000` digit separators).
        if b.is_ascii_digit() {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
                    i += 1;
                } else if c == b'\'' && bytes.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric())
                {
                    i += 2;
                } else {
                    break;
                }
            }
            pending_ns = None;
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        // Identifier (or raw string literal prefix `R"delim(...)delim"`).
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &text[start..i];
            if matches!(ident, "R" | "u8R" | "uR" | "UR" | "LR") && bytes.get(i) == Some(&b'"') {
                let delim_start = i + 1;
                let mut d = delim_start;
                while d < len
                    && d - delim_start <= 16
                    && !matches!(bytes[d], b'(' | b')' | b'\\' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    d += 1;
                }
                if bytes.get(d) == Some(&b'(') {
                    let delim = &bytes[delim_start..d];
                    i = d + 1;
                    while i < len {
                        if bytes[i] == b')'
                            && bytes.get(i + 1..i + 1 + delim.len()) == Some(delim)
                            && bytes.get(i + 1 + delim.len()) == Some(&b'"')
                        {
                            i += 2 + delim.len();
                            break;
                        }
                        i += 1;
                    }
                    pending_ns = None;
                    prev_using = false;
                    prev_inline = false;
                    at_line_start = false;
                    continue;
                }
            }
            if let Some((ref mut next_inline, ref mut segs)) = pending_ns {
                if ident == "inline" {
                    *next_inline = true;
                } else {
                    segs.push((*next_inline, ident.to_owned()));
                    *next_inline = false;
                }
            } else if ident == "namespace" && !prev_using {
                pending_ns = Some((prev_inline, Vec::new()));
            }
            prev_using = ident == "using";
            prev_inline = ident == "inline";
            at_line_start = false;
            continue;
        }

        // Scope separator inside `namespace a::b {`.
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            i += 2;
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        // C++17 attribute inside `namespace [[deprecated]] a {`.
        if b == b'[' && pending_ns.is_some() {
            let mut depth = 1usize;
            i += 1;
            while i < len && depth > 0 {
                match bytes[i] {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    b'"' | b'\'' => {
                        let q = bytes[i];
                        i += 1;
                        while i < len {
                            if bytes[i] == b'\\' {
                                i = (i + 2).min(len);
                                continue;
                            }
                            let done = bytes[i] == q;
                            i += 1;
                            if done {
                                break;
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
                i += 1;
            }
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        if b == b'{' {
            let scope = match pending_ns.take() {
                Some((_, segs)) if segs.is_empty() => CppScope::AnonNamespace,
                Some((_, segs)) => CppScope::Namespace(segs),
                None => CppScope::Other,
            };
            stack.push(scope);
            i += 1;
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        if b == b'}' {
            pending_ns = None;
            stack.pop();
            i += 1;
            prev_using = false;
            prev_inline = false;
            at_line_start = false;
            continue;
        }

        pending_ns = None;
        prev_using = false;
        prev_inline = false;
        at_line_start = false;
        i += 1;
    }

    flush_defs(len, &mut cursor, &stack, &mut out);
    out
}

/// The largest ignore file Justless lets a parser read. Real ones are a few
/// kilobytes, and parsing takes about 400 times a file's size in memory.
const MAX_IGNORE_FILE_BYTES: u64 = 64 << 10;

/// The ignore files a walk outside Git reads in each folder.
const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", ".justlessignore"];

/// Why one of the ignore files `names` in `folder` cannot be parsed safely: it is
/// a named pipe, socket or device, which could block the read, or a file over
/// [`MAX_IGNORE_FILE_BYTES`]. A folder by that name fails to read at once, so it
/// passes.
fn unsafe_ignore_file(folder: &Path, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        let path = folder.join(name);
        // A file it cannot inspect, such as one in a folder it cannot read, is left
        // to the walker, which reports the folder.
        let metadata = fs::metadata(&path).ok()?;
        if !metadata.is_file() && !metadata.is_dir() {
            Some(format!("{name} is not a regular file"))
        } else if metadata.len() > MAX_IGNORE_FILE_BYTES {
            Some(format!(
                "{name} is {} bytes, over the {MAX_IGNORE_FILE_BYTES}-byte limit",
                metadata.len()
            ))
        } else {
            None
        }
    })
}

pub fn inputs(
    workspace: &Workspace,
    skipped: &mut BTreeMap<String, String>,
) -> Result<BTreeSet<String>> {
    let mut patterns = ignore::gitignore::GitignoreBuilder::new(&workspace.root);
    // A checked-in `.justlessignore` is bounded, and must be a regular file, before
    // a parser reads it. In a Git checkout, Git reads `.gitignore` itself.
    if let Some(problem) = unsafe_ignore_file(&workspace.root, &[".justlessignore"]) {
        bail!("{problem}");
    }
    let project_ignores = workspace.root.join(".justlessignore");
    if project_ignores.is_file()
        && let Some(error) = patterns.add(&project_ignores)
    {
        return Err(error).context("read .justlessignore");
    }
    let project_ignores = patterns.build()?;
    if workspace
        .root
        .ancestors()
        .any(|path| path.join(".git").exists())
    {
        // `-t` tags untracked files with `?`, so a tracked `src/target/` module
        // is indexed while an unignored build directory is not.
        let output = workspace.git(&[
            "ls-files",
            "-z",
            "-t",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])?;
        ensure!(
            output.status.success(),
            "list repository files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Ok(nul_paths(&output.stdout)
            .filter_map(|record| {
                let (tag, file) = record.split_at_checked(2)?;
                is_input(file, tag != "? ").then_some(file)
            })
            .filter(|file| {
                !project_ignores
                    .matched_path_or_any_parents(file, false)
                    .is_ignore()
            })
            .map(str::to_owned)
            .collect());
    }
    if let Some(problem) = unsafe_ignore_file(&workspace.root, &IGNORE_FILES) {
        bail!("{problem}");
    }
    let mut files = BTreeSet::new();
    // The walker reads each folder's ignore files as it enters the folder, so a
    // folder whose ignore file could block or exhaust memory is left out, and
    // reported with the unreadable ones.
    let left_out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let noted = std::sync::Arc::clone(&left_out);
    for entry in ignore::WalkBuilder::new(&workspace.root)
        .hidden(false)
        .require_git(false)
        .add_custom_ignore_filename(".justlessignore")
        .filter_entry(move |entry| {
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                return true;
            }
            if excluded(&entry.file_name().to_string_lossy()) {
                return false;
            }
            let Some(problem) = unsafe_ignore_file(entry.path(), &IGNORE_FILES) else {
                return true;
            };
            if let Ok(mut noted) = noted.lock() {
                noted.push((entry.path().to_path_buf(), problem));
            }
            false
        })
        .build()
    {
        // An unreadable directory leaves out its own files, not the project.
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let path = walk_error_path(&error)
                    .and_then(|path| path.strip_prefix(&workspace.root).ok())
                    .and_then(Path::to_str)
                    .filter(|path| !path.is_empty())
                    .unwrap_or(".");
                // The walker wraps the OS error in messages that repeat the path.
                let code = std::iter::successors(
                    error.io_error().map(|io| io as &dyn std::error::Error),
                    |inner| inner.source(),
                )
                .find_map(|inner| inner.downcast_ref::<std::io::Error>()?.raw_os_error());
                let reason = code.map_or_else(
                    || error.to_string(),
                    |code| std::io::Error::from_raw_os_error(code).to_string(),
                );
                skipped.insert(path.to_owned(), format!("unreadable: {reason}"));
                continue;
            }
        };
        if entry.file_type().is_some_and(|kind| kind.is_file())
            && let Some(file) = entry.path().strip_prefix(&workspace.root)?.to_str()
            && is_input(file, false)
        {
            files.insert(file.to_owned());
        }
    }
    if let Ok(left_out) = left_out.lock() {
        for (folder, problem) in left_out.iter() {
            if let Some(folder) = folder
                .strip_prefix(&workspace.root)
                .ok()
                .and_then(Path::to_str)
            {
                skipped.insert(folder.to_owned(), problem.clone());
            }
        }
    }
    Ok(files)
}

fn walk_error_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            walk_error_path(err)
        }
        ignore::Error::Partial(errors) => errors.iter().find_map(walk_error_path),
        _ => None,
    }
}

fn excluded(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".hg" | ".svn" | ".justless" | "target" | "node_modules" | ".venv" | "__pycache__"
    )
}

/// Tracked files may live under a directory named `target`, such as a Rust
/// `mod target;`. Build output under that name is untracked.
fn is_input(file: &str, tracked: bool) -> bool {
    let path = Path::new(file);
    !path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .map(|part| part.as_os_str().to_string_lossy())
        .any(|part| excluded(&part) && !(tracked && part == "target"))
}

fn looks_binary(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0; 8192];
    fs::File::open(path)
        .and_then(|mut file| file.read(&mut head))
        .map_or(true, |read| head[..read].contains(&0))
}

fn is_rust(file: &str) -> bool {
    Path::new(file)
        .extension()
        .is_some_and(|extension| extension == "rs")
}

pub fn nul_paths(bytes: &[u8]) -> impl Iterator<Item = &str> {
    bytes.split(|&byte| byte == 0).filter_map(|bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|value| !value.is_empty())
    })
}

struct Target {
    entry: String,
    name: String,
    package: String,
    /// Directory of the manifest that declares the target.
    directory: String,
    library: bool,
    /// Crate names from the manifest's dependency tables, as `dependencies()` reads them.
    dependencies: BTreeMap<String, Dependency>,
}

fn targets(
    files: &BTreeMap<String, Parsed>,
    manifests: &BTreeMap<String, toml_edit::DocumentMut>,
) -> Vec<Target> {
    let mut targets = Vec::new();
    for (path, manifest) in manifests {
        let Some(package) = manifest
            .get("package")
            .and_then(|item| item.get("name"))
            .and_then(|item| item.as_str())
        else {
            continue;
        };
        let package = rust_name(package);
        let directory = Path::new(path).parent().unwrap();
        let Some(manifest_directory) = normalize(directory) else {
            continue;
        };
        let dependencies = dependencies(directory, manifest, manifests);
        let mut entries = BTreeSet::new();
        let mut add = |path: &str, name: &str, library| {
            if let Some(entry) = normalize(&directory.join(path))
                && files.contains_key(&entry)
                && entries.insert(entry.clone())
            {
                targets.push(Target {
                    entry,
                    name: rust_name(name),
                    package: package.clone(),
                    directory: manifest_directory.clone(),
                    library,
                    dependencies: dependencies.clone(),
                });
            }
        };
        let lib = manifest.get("lib");
        add(
            lib.and_then(|it| it.get("path"))
                .and_then(|it| it.as_str())
                .unwrap_or("src/lib.rs"),
            lib.and_then(|it| it.get("name"))
                .and_then(|it| it.as_str())
                .unwrap_or(&package),
            true,
        );
        for kind in ["bin", "test", "example", "bench"] {
            for item in manifest
                .get(kind)
                .and_then(|item| item.as_array_of_tables())
                .into_iter()
                .flatten()
            {
                if let Some(name) = item.get("name").and_then(|item| item.as_str())
                    && let Some(path) = item.get("path").and_then(|item| item.as_str())
                {
                    add(path, name, false);
                }
            }
        }
        add("src/main.rs", &format!("{package}_bin"), false);
        add("build.rs", &format!("{package}_build"), false);
        for (prefix, kind) in [
            ("src/bin", "bin"),
            ("tests", "test"),
            ("examples", "example"),
            ("benches", "bench"),
        ] {
            let base = directory.join(prefix);
            for file in files.keys() {
                let Ok(relative) = Path::new(file).strip_prefix(&base) else {
                    continue;
                };
                let name = match relative.components().count() {
                    1 if relative.file_name().is_some_and(|name| name != "mod.rs") => {
                        relative.file_stem().and_then(|name| name.to_str())
                    }
                    2 if relative.file_name().is_some_and(|name| name == "main.rs") => {
                        relative.parent().and_then(|path| path.to_str())
                    }
                    _ => None,
                };
                if let Some(name) = name {
                    let path = Path::new(file)
                        .strip_prefix(directory)
                        .unwrap()
                        .to_str()
                        .unwrap();
                    add(path, &format!("{package}_{kind}_{name}"), false);
                }
            }
        }
    }
    targets
}

/// Where a crate name from a manifest's dependency tables leads.
#[derive(Clone)]
enum Dependency {
    /// A path dependency: the directory of the crate it points at.
    Path(String),
    /// `name.workspace = true` whose workspace root manifest is outside the
    /// index, so its source is unknown. It reaches a library with that name
    /// when exactly one is indexed.
    Inherited,
    /// A registry or git dependency, or a path outside the index.
    External,
}

/// The crate names a manifest's dependency tables bring into scope, including
/// platform-specific `[target.….dependencies]`. A path dependency maps to the
/// directory of the crate it points at. A registry or git dependency stays
/// external even when a workspace crate has the same package name, as when a
/// crate tests itself against its published release. `name.workspace = true`
/// takes the source from `[workspace.dependencies]` in the workspace root.
fn dependencies(
    directory: &Path,
    manifest: &toml_edit::DocumentMut,
    manifests: &BTreeMap<String, toml_edit::DocumentMut>,
) -> BTreeMap<String, Dependency> {
    let workspace = workspace_root(directory, manifest, manifests);
    let platforms = manifest
        .get("target")
        .and_then(|item| item.as_table_like())
        .into_iter()
        .flat_map(|table| table.iter().map(|(_, item)| item));
    let mut dependencies = BTreeMap::new();
    for table in std::iter::once(manifest.as_item())
        .chain(platforms)
        .flat_map(|scope| {
            ["dependencies", "dev-dependencies", "build-dependencies"]
                .into_iter()
                .filter_map(|kind| scope.get(kind).and_then(|item| item.as_table_like()))
        })
    {
        for (name, item) in table.iter() {
            let source = if item.get("workspace").and_then(|item| item.as_bool()) == Some(true) {
                match &workspace {
                    Some((root, document)) => document
                        .get("workspace")
                        .and_then(|item| item.get("dependencies"))
                        .and_then(|item| item.get(name))
                        .map_or(Dependency::External, |entry| path_dependency(root, entry)),
                    None => Dependency::Inherited,
                }
            } else {
                path_dependency(directory, item)
            };
            // A crate declared in several tables, such as `[dependencies]` and a
            // `[target.….dependencies]`, resolves through the first path any of them names.
            let entry = dependencies
                .entry(rust_name(name))
                .or_insert(Dependency::External);
            match (&*entry, &source) {
                (Dependency::Path(_), _) | (Dependency::Inherited, Dependency::External) => {}
                _ => *entry = source,
            }
        }
    }
    dependencies
}

fn path_dependency(base: &Path, entry: &toml_edit::Item) -> Dependency {
    entry
        .get("path")
        .and_then(|item| item.as_str())
        .and_then(|path| normalize(&base.join(path)))
        .map_or(Dependency::External, Dependency::Path)
}

/// The workspace root manifest and its directory for the manifest in
/// `directory`: the manifest itself when it declares `[workspace]`, the root
/// that `package.workspace` names, or the nearest enclosing `[workspace]`.
fn workspace_root<'a>(
    directory: &Path,
    manifest: &'a toml_edit::DocumentMut,
    manifests: &'a BTreeMap<String, toml_edit::DocumentMut>,
) -> Option<(PathBuf, &'a toml_edit::DocumentMut)> {
    if manifest.contains_key("workspace") {
        return Some((directory.to_path_buf(), manifest));
    }
    let candidates = match manifest
        .get("package")
        .and_then(|item| item.get("workspace"))
        .and_then(|item| item.as_str())
    {
        Some(root) => vec![directory.join(root)],
        None => directory
            .ancestors()
            .skip(1)
            .map(Path::to_path_buf)
            .collect(),
    };
    candidates.into_iter().find_map(|root| {
        let root = PathBuf::from(normalize(&root)?);
        let document = manifests.get(&normalize(&root.join("Cargo.toml"))?)?;
        document
            .contains_key("workspace")
            .then_some((root, document))
    })
}

fn rust_name(name: &str) -> String {
    name.replace('-', "_")
}

/// The library target of each manifest directory.
fn libraries(targets: &[Target]) -> BTreeMap<&str, usize> {
    targets
        .iter()
        .enumerate()
        .filter(|(_, target)| target.library)
        .map(|(id, target)| (target.directory.as_str(), id))
        .collect()
}

/// The package directories whose types code in each target can hold: its own
/// and those it depends on through path dependencies, directly or through other
/// packages in the workspace. A registry or git dependency reaches no indexed
/// package, even one with the same name.
fn reachable_packages(targets: &[Target]) -> Vec<BTreeSet<&str>> {
    let mut dependencies = BTreeMap::<&str, BTreeSet<&str>>::new();
    for target in targets {
        let reached = dependencies.entry(target.directory.as_str()).or_default();
        for (name, dependency) in &target.dependencies {
            match dependency {
                Dependency::Path(directory) => {
                    reached.insert(directory.as_str());
                }
                // Resolved as `resolve_path` does: the one indexed library of that name.
                Dependency::Inherited => {
                    let mut named = targets
                        .iter()
                        .filter(|t| t.library && (t.name == *name || t.package == *name));
                    if let (Some(only), None) = (named.next(), named.next()) {
                        reached.insert(only.directory.as_str());
                    }
                }
                Dependency::External => {}
            }
        }
    }
    targets
        .iter()
        .map(|target| {
            let mut reached = BTreeSet::new();
            let mut queue = vec![target.directory.as_str()];
            while let Some(directory) = queue.pop() {
                if reached.insert(directory) {
                    queue.extend(dependencies.get(directory).into_iter().flatten().copied());
                }
            }
            reached
        })
        .collect()
}

fn normalize(path: &Path) -> Option<String> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir if relative.pop() => {}
            _ => return None,
        }
    }
    relative.to_str().map(str::to_owned)
}

struct Unit {
    file: String,
    target: Option<usize>,
    module: Vec<String>,
}

impl Unit {
    fn namespace(&self) -> usize {
        self.target.unwrap_or(usize::MAX)
    }
}

fn source_units(files: &BTreeMap<String, Parsed>, targets: &[Target]) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut covered = BTreeSet::new();
    for (target_id, target) in targets.iter().enumerate() {
        let mut queue = VecDeque::from([(target.entry.clone(), Vec::new(), BTreeSet::new())]);
        while let Some((file, module, mut ancestry)) = queue.pop_front() {
            if !ancestry.insert(file.clone()) {
                continue;
            }
            covered.insert(file.clone());
            let path = Path::new(&file);
            let directory = path.parent().unwrap();
            let base =
                if file == target.entry || path.file_name().is_some_and(|name| name == "mod.rs") {
                    directory.to_path_buf()
                } else {
                    directory.join(path.file_stem().unwrap())
                };
            for child in &files[&file].syntax.modules {
                let Some((name, inline)) = child.path.split_last() else {
                    continue;
                };
                let mut directory = base.clone();
                directory.extend(inline);
                let options = if let Some(path) = &child.override_path {
                    let parent = if inline.is_empty() {
                        Path::new(&file).parent().unwrap()
                    } else {
                        &directory
                    };
                    vec![parent.join(path)]
                } else {
                    vec![
                        directory.join(format!("{name}.rs")),
                        directory.join(name).join("mod.rs"),
                    ]
                };
                for child_file in options
                    .iter()
                    .filter_map(|path| normalize(path))
                    .filter(|path| files.contains_key(path))
                {
                    queue.push_back((child_file, joined(&module, &child.path), ancestry.clone()));
                }
            }
            units.push(Unit {
                file,
                target: Some(target_id),
                module,
            });
        }
    }
    for file in files
        .keys()
        .filter(|file| is_rust(file) && !covered.contains(*file))
    {
        let path = Path::new(file);
        let target = targets
            .iter()
            .enumerate()
            .filter(|(_, target)| {
                target.library
                    && Path::new(&target.entry)
                        .parent()
                        .is_some_and(|parent| path.starts_with(parent))
            })
            .max_by_key(|(_, target)| Path::new(&target.entry).components().count());
        let base = target
            .map(|(_, target)| Path::new(&target.entry).parent().unwrap())
            .unwrap_or(Path::new(""));
        let relative = path.strip_prefix(base).unwrap().with_extension("");
        let module = relative
            .components()
            .filter_map(|part| part.as_os_str().to_str())
            .filter(|name| *name != "mod")
            .map(str::to_owned)
            .collect();
        units.push(Unit {
            file: file.clone(),
            target: target.map(|(id, _)| id),
            module,
        });
    }
    units
}

fn joined(left: &[String], right: &[String]) -> Vec<String> {
    left.iter().chain(right).cloned().collect()
}

fn joined_slices<'a>(left: &'a [String], right: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    out.extend(left.iter().map(String::as_str));
    out.extend_from_slice(right);
    out
}

struct Binding<'a> {
    from: Option<usize>,
    import: &'a Import,
}

struct Resolver<'a> {
    aliases: HashSet<&'a str>,
    precise: HashMap<usize, HashMap<Vec<&'a str>, Vec<usize>>>,
    imports: HashMap<usize, HashMap<Vec<&'a str>, Vec<Binding<'a>>>>,
    libraries: BTreeMap<&'a str, usize>,
    /// The package directories each target can reach, by target.
    reach: Vec<BTreeSet<&'a str>>,
    /// The target that defines each Rust definition, by definition.
    owners: Vec<Option<usize>>,
    /// The namespace (`unit.namespace()`) of each Rust definition.
    def_namespace: Vec<usize>,
    /// Full module+symbol path of each Rust definition inside its namespace.
    def_path: Vec<Vec<&'a str>>,
    /// Length of the module prefix inside `def_path[id]`.
    def_module_len: Vec<usize>,
    /// Return/declared type of each Rust function, method, alias, const, or static.
    def_returns: Vec<Option<&'a TypeRef>>,
    /// Generic pass-through signature for functions like `fn lock<T>(&Mutex<T>) -> MutexGuard<T>`.
    def_passthroughs: Vec<Option<&'a GenericPassthrough>>,
    /// Named/tuple fields of each Rust struct/union, indexed by struct `def_id`.
    struct_fields: HashMap<usize, HashMap<&'a str, &'a TypeRef>>,
    /// Workspace supertraits for each local trait `def_id`.
    trait_supertraits: HashMap<usize, Vec<usize>>,
    /// Local workspace traits implemented by each concrete workspace type `def_id`.
    type_traits: HashMap<usize, Vec<usize>>,
    targets: &'a [Target],
    definitions: &'a [Definition],
    by_name: HashMap<&'a str, &'a [usize]>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LockFlavor {
    Std,
    ParkingLot,
    Tokio,
}

/// The evaluated type of a deferred receiver expression.
#[derive(Clone, Eq, PartialEq)]
enum EvalType<'a> {
    Workspace {
        def_id: usize,
        extra_traits: Vec<usize>,
        wrappers: Vec<Wrapper>,
        key: Option<Box<EvalType<'a>>>,
        err: Option<Box<EvalType<'a>>>,
        is_async: bool,
    },
    External {
        namespace: usize,
        module: Vec<&'a str>,
        path: Vec<&'a str>,
        wrappers: Vec<Wrapper>,
        key: Option<Box<EvalType<'a>>>,
        err: Option<Box<EvalType<'a>>>,
        is_async: bool,
    },
    Pair {
        first: Option<Box<EvalType<'a>>>,
        second: Option<Box<EvalType<'a>>>,
    },
}

impl<'a> EvalType<'a> {
    fn workspace(def_id: usize) -> Self {
        Self::Workspace {
            def_id,
            extra_traits: Vec::new(),
            wrappers: Vec::new(),
            key: None,
            err: None,
            is_async: false,
        }
    }

    fn wrappers(&self) -> &[Wrapper] {
        match self {
            Self::Workspace { wrappers, .. } | Self::External { wrappers, .. } => wrappers,
            Self::Pair { .. } => &[],
        }
    }

    fn is_async(&self) -> bool {
        match self {
            Self::Workspace { is_async, .. } | Self::External { is_async, .. } => *is_async,
            Self::Pair { .. } => false,
        }
    }

    fn is_empty_external(&self) -> bool {
        matches!(self, Self::External { path, .. } if path.is_empty())
    }

    fn with_async(self, new_async: bool) -> Self {
        match self {
            Self::Workspace {
                def_id,
                extra_traits,
                wrappers,
                key,
                err,
                ..
            } => Self::Workspace {
                def_id,
                extra_traits,
                wrappers,
                key,
                err,
                is_async: new_async,
            },
            Self::External {
                namespace,
                module,
                path,
                wrappers,
                key,
                err,
                ..
            } => Self::External {
                namespace,
                module,
                path,
                wrappers,
                key,
                err,
                is_async: new_async,
            },
            Self::Pair { .. } => self,
        }
    }

    fn push_wrapper(mut self, wrapper: Wrapper) -> Option<Self> {
        match &mut self {
            Self::Workspace { wrappers, .. } | Self::External { wrappers, .. } => {
                if wrappers.len() >= MAX_WRAPPERS {
                    return None;
                }
                wrappers.insert(0, wrapper);
                Some(self)
            }
            Self::Pair { .. } => None,
        }
    }

    fn pop_wrapper(mut self) -> Option<(Wrapper, Self)> {
        match &mut self {
            Self::Workspace { wrappers, .. } | Self::External { wrappers, .. } => {
                if wrappers.is_empty() {
                    return None;
                }
                let top = wrappers.remove(0);
                Some((top, self))
            }
            Self::Pair { .. } => None,
        }
    }

    fn replace_top_wrapper(mut self, replacement: &[Wrapper]) -> Option<Self> {
        match &mut self {
            Self::Workspace { wrappers, .. } | Self::External { wrappers, .. } => {
                if wrappers.is_empty() {
                    return None;
                }
                if wrappers.len() - 1 + replacement.len() > MAX_WRAPPERS {
                    return None;
                }
                wrappers.splice(0..1, replacement.iter().copied());
                Some(self)
            }
            Self::Pair { .. } => None,
        }
    }

    fn clear_key(mut self) -> Self {
        match &mut self {
            Self::Workspace { key, .. } | Self::External { key, .. } => *key = None,
            Self::Pair { .. } => {}
        }
        self
    }

    fn take_key(&self) -> Option<EvalType<'a>> {
        match self {
            Self::Workspace { key, .. } | Self::External { key, .. } => key.as_deref().cloned(),
            Self::Pair { .. } => None,
        }
    }

    fn clear_err(mut self) -> Self {
        match &mut self {
            Self::Workspace { err, .. } | Self::External { err, .. } => *err = None,
            Self::Pair { .. } => {}
        }
        self
    }

    fn take_err(&self) -> Option<EvalType<'a>> {
        match self {
            Self::Workspace { err, .. } | Self::External { err, .. } => err.as_deref().cloned(),
            Self::Pair { .. } => None,
        }
    }

    fn into_pair_from_map(self) -> Option<Self> {
        let key = self.take_key();
        let (_, val) = self.clear_err().pop_wrapper()?;
        let val = val.clear_key();
        let second = (!val.is_empty_external()).then(|| Box::new(val));
        Some(Self::Pair {
            first: key.map(Box::new),
            second,
        })
    }
}

/// Import hops one reference may follow. A glob such as `use super::*` spends a
/// hop and can reach the imports of the module it names. A named import ends the chain.
const IMPORT_HOPS: u8 = 3;

/// Maximum type-alias hops followed during receiver evaluation.
const ALIAS_HOPS: usize = 4;

impl<'a> Resolver<'a> {
    fn def_module(&self, id: usize) -> &[&'a str] {
        &self.def_path[id][..self.def_module_len[id]]
    }

    /// Whether code in `unit` can call a method that definition `id` declares.
    /// A crate can only hold values of its own types and its dependencies', so
    /// `thread::Builder::new().name(…)` in one crate is not a call to a `name`
    /// method of a crate it does not depend on. Only a library is shared: a
    /// method of a test, example, bench, binary or build script is reachable
    /// from that target alone. Code outside a known target can reach any method.
    fn reaches(&self, unit: &Unit, id: usize) -> bool {
        match (unit.target, self.owners[id]) {
            (Some(from), Some(owner)) => {
                owner == from
                    || (self.targets[owner].library
                        && self.reach[from].contains(self.targets[owner].directory.as_str()))
            }
            _ => true,
        }
    }

    /// Targets of one reference: its own target, or every definition that shares
    /// that path (marked possible), plus the type that owns an enum variant or
    /// associated item, such as `Status` in `Status::Open` or `Widget` in `Widget::new()`.
    #[allow(clippy::too_many_arguments)]
    fn resolve(
        &self,
        unit: &'a Unit,
        unit_module: &[&'a str],
        from: Option<usize>,
        reference: &'a Reference,
        receiver: Option<&'a ReceiverChain>,
        ref_path: &mut Vec<&'a str>,
        ref_module: &mut Vec<&'a str>,
        resolved: &mut Vec<(usize, Kind, bool)>,
    ) {
        resolved.clear();
        if reference.kind == Kind::Data {
            return;
        }
        let path = &reference.path;
        if reference.inferred_receiver {
            let Some(name) = path.first() else { return };
            if let Some(chain) = receiver {
                let module = if reference.module.is_empty() {
                    unit_module
                } else {
                    ref_module.clear();
                    ref_module.extend_from_slice(unit_module);
                    ref_module.extend(reference.module.iter().map(String::as_str));
                    ref_module.as_slice()
                };
                if let Some(eval) = self.eval_receiver(unit, module, from, chain) {
                    self.resolve_method_on_eval(
                        unit,
                        module,
                        from,
                        reference,
                        eval,
                        name.as_str(),
                        resolved,
                    );
                    return;
                }
            }
            self.resolve_by_method_name(unit, from, reference, name, resolved);
            return;
        }
        // Every resolution keeps the last segment, unless a single-segment path
        // is an import alias. Most unresolvable names (std items, locals) stop here.
        let want_full = path.last().is_some_and(|last| {
            self.by_name.contains_key(last.as_str())
                || (path.len() == 1 && self.aliases.contains(last.as_str()))
        });
        let want_parent = path.len() > 1 && {
            let prev = path[path.len() - 2].as_str();
            self.by_name.contains_key(prev) || (path.len() == 2 && self.aliases.contains(prev))
        };
        if !want_full && !want_parent {
            return;
        }
        ref_path.clear();
        ref_path.extend(path.iter().map(String::as_str));
        let module = if reference.module.is_empty() {
            unit_module
        } else {
            ref_module.clear();
            ref_module.extend_from_slice(unit_module);
            ref_module.extend(reference.module.iter().map(String::as_str));
            ref_module.as_slice()
        };
        let mut found_full = false;
        if want_full && let Some(ids) = self.lookup(unit, module, from, reference, ref_path) {
            found_full = true;
            let inferred = ids.len() > 1;
            resolved.extend(ids.iter().map(|&id| (id, reference.kind, inferred)));
        }
        let mut parent_alias: Option<usize> = None;
        let mut parent_trait_or_type: Option<usize> = None;
        if want_parent
            && let Some(ids) = self.lookup(
                unit,
                module,
                from,
                reference,
                &ref_path[..ref_path.len() - 1],
            )
        {
            if !found_full
                && reference.kind == Kind::Method
                && let [only] = ids
            {
                match self.definitions[*only].kind.as_str() {
                    "type" | "associated type" => parent_alias = Some(*only),
                    "trait" | "struct" | "enum" | "union" => parent_trait_or_type = Some(*only),
                    _ => {}
                }
            }
            let kind = if reference.kind == Kind::Import {
                Kind::Import
            } else {
                Kind::Reference
            };
            let inferred = ids.len() > 1;
            resolved.extend(
                ids.iter()
                    .filter(|&&id| {
                        matches!(
                            self.definitions[id].kind.as_str(),
                            "struct" | "enum" | "union" | "trait" | "trait alias" | "type"
                        )
                    })
                    .map(|&id| (id, kind, inferred)),
            );
        }
        if !found_full
            && reference.kind == Kind::Method
            && let Some(alias_id) = parent_alias
            && let Some(target) = self.expand_alias_once(alias_id)
            && let Some(name) = path.last()
        {
            self.resolve_method_on_eval(
                unit,
                module,
                from,
                reference,
                target,
                name.as_str(),
                resolved,
            );
            return;
        }
        if !found_full
            && reference.kind == Kind::Method
            && let Some(owner_id) = parent_trait_or_type
            && let Some(name) = path.last()
        {
            let matches = self.lookup_method_with_traits(owner_id, &[], name.as_str());
            if !matches.is_empty() {
                let inferred = matches.len() > 1;
                resolved.extend(matches.into_iter().map(|id| (id, reference.kind, inferred)));
                return;
            }
        }
        // A method on a declared `Box<Widget>`, `Rc<Widget>`, `Arc<Widget>` or
        // generic `T` that resolved to nothing can deref to a workspace type, so
        // it is matched by name as a call on an untyped receiver is. Any other
        // type outside the index, such as `String` or `syn::Ident`, reaches a
        // workspace method only through an impl that resolved above.
        if resolved.is_empty()
            && reference.kind == Kind::Method
            && let [.., owner, name] = path.as_slice()
            && !self.by_name.contains_key(owner.as_str())
            && may_deref_to_workspace_type(owner)
        {
            self.resolve_by_method_name(unit, from, reference, name, resolved);
        }
    }

    fn eval_receiver(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        chain: &'a ReceiverChain,
    ) -> Option<EvalType<'a>> {
        self.eval_chain_parts(unit, module, from, &chain.root, &chain.steps, 0)
    }

    fn eval_expr(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        expr: &'a ReceiverExpr,
        arg_depth: u8,
    ) -> Option<EvalType<'a>> {
        self.eval_chain_parts(unit, module, from, &expr.root, &expr.steps, arg_depth)
    }

    fn eval_chain_parts(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        root: &'a ReceiverRoot,
        steps: &'a [ReceiverStep],
        arg_depth: u8,
    ) -> Option<EvalType<'a>> {
        let mut cur = self.eval_root(unit, module, from, root, arg_depth)?;
        for step in steps {
            cur = self.apply_step(unit, module, from, cur, step, 0)?;
        }
        Some(cur)
    }

    fn eval_root(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        root: &'a ReceiverRoot,
        arg_depth: u8,
    ) -> Option<EvalType<'a>> {
        match root {
            ReceiverRoot::Type(ty) => self.resolve_type_ref(unit.namespace(), module, from, ty),
            ReceiverRoot::Call(path) => {
                self.eval_call_root(unit, module, from, path, None, arg_depth)
            }
            ReceiverRoot::CallWithArg { path, arg } => {
                self.eval_call_root(unit, module, from, path, Some(arg.as_ref()), arg_depth)
            }
            ReceiverRoot::Value(path) => {
                let slices: Vec<&'a str> = path.iter().map(String::as_str).collect();
                if let Some(ids) = self.lookup_value_path(unit, module, from, &slices) {
                    if let [only] = ids
                        && self.definitions[*only].kind == "struct"
                    {
                        return Some(EvalType::workspace(*only));
                    }
                    let mut agreed: Option<EvalType<'a>> = None;
                    for &id in ids {
                        if !matches!(
                            self.definitions[id].kind.as_str(),
                            "constant" | "static" | "associated constant"
                        ) {
                            return None;
                        }
                        let ty = self.def_returns.get(id).copied().flatten()?;
                        let eval = self.resolve_type_ref(
                            self.def_namespace[id],
                            self.def_module(id),
                            None,
                            ty,
                        )?;
                        match &agreed {
                            Some(prev) if prev != &eval => return None,
                            None => agreed = Some(eval),
                            Some(_) => {}
                        }
                    }
                    return agreed;
                }
                let (&last, parent) = slices.split_last()?;
                if parent.is_empty() || !last.starts_with(|c: char| c.is_ascii_uppercase()) {
                    return None;
                }
                let [parent_id] = self.lookup_value_path(unit, module, from, parent)? else {
                    return None;
                };
                match self.peel_aliases(EvalType::workspace(*parent_id)) {
                    EvalType::Workspace {
                        def_id,
                        wrappers,
                        is_async: false,
                        ..
                    } if wrappers.is_empty() && self.definitions[def_id].kind == "enum" => {
                        Some(EvalType::workspace(def_id))
                    }
                    _ => None,
                }
            }
        }
    }

    fn eval_call_root(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        path: &'a [String],
        arg: Option<&'a ReceiverExpr>,
        arg_depth: u8,
    ) -> Option<EvalType<'a>> {
        let slices: Vec<&'a str> = path.iter().map(String::as_str).collect();
        if let Some(ids) = self.lookup_value_path(unit, module, from, &slices) {
            if let Some(ret) = self.resolve_call_return(ids) {
                return Some(ret);
            }
            if let Some(arg_expr) = arg
                && arg_depth < 4
            {
                return self.resolve_passthrough_return(
                    ids,
                    unit,
                    module,
                    from,
                    arg_expr,
                    arg_depth + 1,
                );
            }
            return None;
        }
        let (&last, parent) = slices.split_last()?;
        if parent.is_empty() {
            return None;
        }
        let parent_ids = self.lookup_value_path(unit, module, from, parent)?;
        let [parent_id] = parent_ids else {
            return None;
        };
        let concrete = match self.peel_aliases(EvalType::workspace(*parent_id)) {
            EvalType::Workspace {
                def_id,
                wrappers,
                is_async: false,
                ..
            } if wrappers.is_empty() => def_id,
            _ => return None,
        };
        if concrete != *parent_id
            && let Some(ids) = self.lookup_method_on_def(concrete, last)
        {
            if let Some(ret) = self.resolve_call_return(ids) {
                return Some(ret);
            }
            if let Some(arg_expr) = arg
                && arg_depth < 4
            {
                return self.resolve_passthrough_return(
                    ids,
                    unit,
                    module,
                    from,
                    arg_expr,
                    arg_depth + 1,
                );
            }
            return None;
        }
        let kind = self.definitions[concrete].kind.as_str();
        if kind == "enum" && last.starts_with(|c: char| c.is_ascii_uppercase()) {
            return Some(EvalType::workspace(concrete));
        }
        if matches!(kind, "struct" | "enum" | "union") {
            return match last {
                "default" | "from" | "clone" => Some(EvalType::workspace(concrete)),
                "try_from" | "from_str" => Some(EvalType::Workspace {
                    def_id: concrete,
                    extra_traits: Vec::new(),
                    wrappers: vec![Wrapper::Fallible],
                    key: None,
                    err: None,
                    is_async: false,
                }),
                _ => None,
            };
        }
        None
    }

    fn resolve_passthrough_return(
        &self,
        ids: &[usize],
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        arg_expr: &'a ReceiverExpr,
        arg_depth: u8,
    ) -> Option<EvalType<'a>> {
        let mut arg_eval: Option<EvalType<'a>> = None;
        let mut agreed: Option<EvalType<'a>> = None;
        for &id in ids {
            if !matches!(self.definitions[id].kind.as_str(), "function" | "method") {
                return None;
            }
            let pt = self.def_passthroughs.get(id).copied().flatten()?;
            let evaluated = match &arg_eval {
                Some(cached) => cached.clone(),
                None => {
                    let ev = self.eval_expr(unit, module, from, arg_expr, arg_depth)?;
                    arg_eval = Some(ev.clone());
                    ev
                }
            };
            let mut inner = self.match_passthrough_param(evaluated, &pt.param_wrappers)?;
            let mut ret_wrappers = self.upgrade_lock_wrappers(
                self.def_namespace[id],
                self.def_module(id),
                None,
                &pt.return_wrappers,
            );
            for w in ret_wrappers.drain(..).rev() {
                inner = inner.push_wrapper(w)?;
            }
            let result = inner.with_async(pt.is_async);
            match &agreed {
                Some(prev) if prev != &result => return None,
                None => agreed = Some(result),
                Some(_) => {}
            }
        }
        agreed
    }

    fn match_passthrough_param(
        &self,
        mut arg: EvalType<'a>,
        param_wrappers: &[Wrapper],
    ) -> Option<EvalType<'a>> {
        if arg.is_async() || matches!(arg, EvalType::Pair { .. }) {
            return None;
        }
        for &expected in param_wrappers {
            let mut matched = false;
            for _ in 0..=(ALIAS_HOPS + MAX_WRAPPERS) {
                arg = self.peel_aliases(arg);
                if arg.is_async() {
                    return None;
                }
                let Some(&top) = arg.wrappers().first() else {
                    break;
                };
                if expected == Wrapper::Fallible && top == Wrapper::LockPending {
                    arg = arg.replace_top_wrapper(&[Wrapper::Guard])?;
                    matched = true;
                    break;
                }
                if wrappers_compatible_for_param(expected, top) {
                    let (popped, rest) = arg.pop_wrapper()?;
                    arg = if popped == Wrapper::Fallible {
                        rest.clear_err()
                    } else {
                        rest
                    };
                    matched = true;
                    break;
                }
                if top.is_auto_deref() {
                    let (_, rest) = arg.pop_wrapper()?;
                    arg = rest;
                    continue;
                }
                break;
            }
            if !matched {
                return None;
            }
        }
        Some(arg)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_step(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        cur: EvalType<'a>,
        step: &'a ReceiverStep,
        depth: usize,
    ) -> Option<EvalType<'a>> {
        if depth > ALIAS_HOPS + MAX_WRAPPERS {
            return None;
        }
        match step {
            ReceiverStep::Await => {
                if cur.is_async() {
                    return Some(cur.with_async(false));
                }
                if cur.wrappers().first() == Some(&Wrapper::LockPending) {
                    return cur.replace_top_wrapper(&[Wrapper::Guard]);
                }
                if cur.wrappers().is_empty()
                    && let EvalType::Workspace { def_id, .. } = &cur
                    && let Some(next) = self.expand_alias_once(*def_id)
                {
                    return self.apply_step(unit, module, from, next, step, depth + 1);
                }
                None
            }
            ReceiverStep::Wrap(wrapper) => {
                if cur.is_async() {
                    return None;
                }
                let upgraded = self.upgrade_lock_wrapper(unit.namespace(), module, from, *wrapper);
                cur.push_wrapper(upgraded)
            }
            ReceiverStep::Unwrap => {
                if cur.is_async() {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(Wrapper::Fallible) => {
                        let (_, rest) = cur.clear_err().pop_wrapper()?;
                        (!rest.is_empty_external()).then_some(rest)
                    }
                    Some(Wrapper::LockPending) => cur.replace_top_wrapper(&[Wrapper::Guard]),
                    Some(w) if w.is_auto_deref() => {
                        let (_, rest) = cur.pop_wrapper()?;
                        self.apply_step(unit, module, from, rest, step, depth + 1)
                    }
                    None => {
                        let peeled = self.peel_aliases(cur);
                        if peeled.wrappers().is_empty() {
                            None
                        } else {
                            self.apply_step(unit, module, from, peeled, step, depth + 1)
                        }
                    }
                    _ => None,
                }
            }
            ReceiverStep::UnwrapErr => {
                if cur.is_async() {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(Wrapper::LockPending) => {
                        cur.replace_top_wrapper(&[Wrapper::PoisonError, Wrapper::Guard])
                    }
                    Some(Wrapper::Fallible) => cur.take_err(),
                    Some(w) if w.is_auto_deref() => {
                        let (_, rest) = cur.pop_wrapper()?;
                        self.apply_step(unit, module, from, rest, step, depth + 1)
                    }
                    None => {
                        let peeled = self.peel_aliases(cur);
                        if peeled.wrappers().is_empty() {
                            None
                        } else {
                            self.apply_step(unit, module, from, peeled, step, depth + 1)
                        }
                    }
                    _ => None,
                }
            }
            ReceiverStep::Deref => {
                if cur.is_async() || matches!(cur, EvalType::Pair { .. }) {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(w) if w.is_auto_deref() => cur.pop_wrapper().map(|(_, rest)| rest),
                    None => {
                        if let EvalType::Workspace { def_id, .. } = &cur
                            && let Some(next) = self.expand_alias_once(*def_id)
                        {
                            return self.apply_step(unit, module, from, next, step, depth + 1);
                        }
                        Some(cur)
                    }
                    _ => None,
                }
            }
            ReceiverStep::Index => {
                if cur.is_async() {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(Wrapper::Collection) => cur.pop_wrapper().map(|(_, rest)| rest),
                    Some(Wrapper::Map) => {
                        let (_, val) = cur.pop_wrapper()?;
                        let val = val.clear_key();
                        (!val.is_empty_external()).then_some(val)
                    }
                    Some(w) if w.is_auto_deref() => {
                        let (_, rest) = cur.pop_wrapper()?;
                        self.apply_step(unit, module, from, rest, step, depth + 1)
                    }
                    None => {
                        let peeled = self.peel_aliases(cur);
                        if peeled.wrappers().is_empty() {
                            None
                        } else {
                            self.apply_step(unit, module, from, peeled, step, depth + 1)
                        }
                    }
                    _ => None,
                }
            }
            ReceiverStep::IterElem => {
                if cur.is_async() {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(
                        Wrapper::Collection | Wrapper::Set | Wrapper::Iter | Wrapper::Fallible,
                    ) => {
                        let (top, rest) = cur.pop_wrapper()?;
                        let rest = if top == Wrapper::Fallible {
                            rest.clear_err()
                        } else {
                            rest
                        };
                        (!rest.is_empty_external()).then_some(rest)
                    }
                    Some(Wrapper::Map | Wrapper::MapIter) => cur.into_pair_from_map(),
                    Some(Wrapper::EnumerateIter) => {
                        let (_, val) = cur.pop_wrapper()?;
                        let second = (!val.is_empty_external()).then(|| Box::new(val));
                        Some(EvalType::Pair {
                            first: None,
                            second,
                        })
                    }
                    Some(w) if w.is_auto_deref() => {
                        let (_, rest) = cur.pop_wrapper()?;
                        self.apply_step(unit, module, from, rest, step, depth + 1)
                    }
                    None => {
                        let peeled = self.peel_aliases(cur);
                        if peeled.wrappers().is_empty() {
                            None
                        } else {
                            self.apply_step(unit, module, from, peeled, step, depth + 1)
                        }
                    }
                    _ => None,
                }
            }
            ReceiverStep::ClosureItem => {
                if cur.is_async() {
                    return None;
                }
                match cur.wrappers().first().copied() {
                    Some(
                        Wrapper::Iter
                        | Wrapper::Fallible
                        | Wrapper::Collection
                        | Wrapper::Set
                        | Wrapper::MapEntry,
                    ) => {
                        let (top, rest) = cur.pop_wrapper()?;
                        let rest = match top {
                            Wrapper::MapEntry => rest.clear_key(),
                            Wrapper::Fallible => rest.clear_err(),
                            _ => rest,
                        };
                        (!rest.is_empty_external()).then_some(rest)
                    }
                    Some(Wrapper::Map | Wrapper::MapIter) => cur.into_pair_from_map(),
                    Some(Wrapper::EnumerateIter) => {
                        let (_, val) = cur.pop_wrapper()?;
                        let second = (!val.is_empty_external()).then(|| Box::new(val));
                        Some(EvalType::Pair {
                            first: None,
                            second,
                        })
                    }
                    Some(w) if w.is_auto_deref() => {
                        let (_, rest) = cur.pop_wrapper()?;
                        self.apply_step(unit, module, from, rest, step, depth + 1)
                    }
                    None => {
                        let peeled = self.peel_aliases(cur);
                        if peeled.wrappers().is_empty() {
                            None
                        } else {
                            self.apply_step(unit, module, from, peeled, step, depth + 1)
                        }
                    }
                    _ => None,
                }
            }
            ReceiverStep::TupleField(idx) => match cur {
                EvalType::Pair { first, second } => match idx {
                    0 => first.map(|b| *b),
                    1 => second.map(|b| *b),
                    _ => None,
                },
                other => {
                    if other.is_async() {
                        return None;
                    }
                    match other.wrappers().first().copied() {
                        Some(Wrapper::MapPair) => match idx {
                            0 => other.take_key(),
                            1 => {
                                let (_, val) = other.pop_wrapper()?;
                                let val = val.clear_key();
                                (!val.is_empty_external()).then_some(val)
                            }
                            _ => None,
                        },
                        Some(w) if w.is_auto_deref() => {
                            let (_, rest) = other.pop_wrapper()?;
                            self.apply_step(unit, module, from, rest, step, depth + 1)
                        }
                        _ => None,
                    }
                }
            },
            ReceiverStep::Field(name) => {
                if cur.is_async() || matches!(cur, EvalType::Pair { .. }) {
                    return None;
                }
                let mut target = cur;
                for _ in 0..=(ALIAS_HOPS + MAX_WRAPPERS) {
                    target = self.peel_aliases(target);
                    if target.is_async() {
                        return None;
                    }
                    if let Some(&top) = target.wrappers().first() {
                        if top.is_auto_deref() {
                            let (_, rest) = target.pop_wrapper()?;
                            target = rest;
                            continue;
                        }
                        return None;
                    }
                    break;
                }
                match target {
                    EvalType::Workspace {
                        def_id,
                        wrappers,
                        is_async: false,
                        ..
                    } if wrappers.is_empty() => {
                        let field_ty = if let Some((pat_name, member)) = name.split_once("::") {
                            if self.definitions[def_id].kind == "enum" {
                                self.struct_fields.get(&def_id)?.get(name.as_str())?
                            } else if self.definitions[def_id].kind == "struct"
                                && self
                                    .pat_name_matches_struct(unit, module, from, pat_name, def_id)
                            {
                                self.struct_fields.get(&def_id)?.get(member)?
                            } else {
                                return None;
                            }
                        } else {
                            self.struct_fields.get(&def_id)?.get(name.as_str())?
                        };
                        self.resolve_type_ref(
                            self.def_namespace[def_id],
                            self.def_module(def_id),
                            None,
                            field_ty,
                        )
                    }
                    EvalType::External {
                        namespace,
                        module: ext_module,
                        path,
                        wrappers,
                        is_async: false,
                        ..
                    } if wrappers.is_empty() && path.len() >= 2 && !name.contains("::") => {
                        let (&variant, parent) = path.split_last()?;
                        let local_from = ((namespace, ext_module.as_slice())
                            == (unit.namespace(), module))
                            .then_some(from)
                            .flatten();
                        let [parent_id] = self.resolve_path(
                            namespace,
                            &ext_module,
                            local_from,
                            parent,
                            IMPORT_HOPS,
                            0,
                        )?
                        else {
                            return None;
                        };
                        let EvalType::Workspace {
                            def_id,
                            wrappers,
                            is_async: false,
                            ..
                        } = self.peel_aliases(EvalType::workspace(*parent_id))
                        else {
                            return None;
                        };
                        if !wrappers.is_empty() || self.definitions[def_id].kind != "enum" {
                            return None;
                        }
                        let key = format!("{variant}::{name}");
                        let field_ty = self.struct_fields.get(&def_id)?.get(key.as_str())?;
                        self.resolve_type_ref(
                            self.def_namespace[def_id],
                            self.def_module(def_id),
                            None,
                            field_ty,
                        )
                    }
                    _ => None,
                }
            }
            ReceiverStep::Method(name) => {
                if cur.is_async() || matches!(cur, EvalType::Pair { .. }) {
                    return None;
                }
                let method = name.as_str();
                if let Some(&top) = cur.wrappers().first() {
                    if let Some(outer_name) = top.outer_type_name()
                        && let Some(ids) = self.resolve_path(
                            unit.namespace(),
                            module,
                            from,
                            &[outer_name, method],
                            IMPORT_HOPS,
                            0,
                        )
                    {
                        return self.resolve_call_return(ids);
                    }
                    return match top {
                        Wrapper::Fallible => apply_fallible_method(cur, method),
                        Wrapper::Mutex => match method {
                            "lock" => cur.replace_top_wrapper(&[Wrapper::LockPending]),
                            "try_lock" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible])
                            }
                            _ => None,
                        },
                        Wrapper::DirectMutex => match method {
                            "lock" => cur.replace_top_wrapper(&[Wrapper::Guard]),
                            "try_lock" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => cur.pop_wrapper().map(|(_, r)| r),
                            _ => None,
                        },
                        Wrapper::AsyncMutex => match method {
                            "lock" => cur
                                .replace_top_wrapper(&[Wrapper::Guard])
                                .map(|t| t.with_async(true)),
                            "try_lock" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => cur.pop_wrapper().map(|(_, r)| r),
                            _ => None,
                        },
                        Wrapper::RwLock => match method {
                            "read" | "write" => cur.replace_top_wrapper(&[Wrapper::LockPending]),
                            "try_read" | "try_write" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible])
                            }
                            _ => None,
                        },
                        Wrapper::DirectRwLock => match method {
                            "read" | "write" => cur.replace_top_wrapper(&[Wrapper::Guard]),
                            "try_read" | "try_write" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => cur.pop_wrapper().map(|(_, r)| r),
                            _ => None,
                        },
                        Wrapper::AsyncRwLock => match method {
                            "read" | "write" => cur
                                .replace_top_wrapper(&[Wrapper::Guard])
                                .map(|t| t.with_async(true)),
                            "try_read" | "try_write" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" => cur.pop_wrapper().map(|(_, r)| r),
                            _ => None,
                        },
                        Wrapper::LockPending => match method {
                            "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else"
                            | "unwrap_or_default" | "unwrap_unchecked" => {
                                cur.replace_top_wrapper(&[Wrapper::Guard])
                            }
                            "unwrap_err" | "expect_err" => {
                                cur.replace_top_wrapper(&[Wrapper::PoisonError, Wrapper::Guard])
                            }
                            "ok" => cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard]),
                            "err" => cur.replace_top_wrapper(&[
                                Wrapper::Fallible,
                                Wrapper::PoisonError,
                                Wrapper::Guard,
                            ]),
                            "map_err" | "context" | "with_context" | "inspect" | "inspect_err"
                            | "as_ref" | "as_mut" => Some(cur),
                            _ => None,
                        },
                        Wrapper::PoisonError => match method {
                            "into_inner" | "get_ref" | "get_mut" => {
                                cur.pop_wrapper().map(|(_, r)| r)
                            }
                            _ => None,
                        },
                        Wrapper::RefCell => match method {
                            "borrow" | "borrow_mut" => cur.replace_top_wrapper(&[Wrapper::Guard]),
                            "try_borrow" | "try_borrow_mut" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::Guard])
                            }
                            "into_inner" | "get_mut" | "take" | "replace" => {
                                cur.pop_wrapper().map(|(_, r)| r)
                            }
                            "clone" => Some(cur),
                            _ => None,
                        },
                        Wrapper::Cell => match method {
                            "get" | "get_mut" | "into_inner" | "take" | "replace" | "as_ref"
                            | "as_mut" => cur.pop_wrapper().map(|(_, r)| r),
                            "clone" => Some(cur),
                            _ => None,
                        },
                        Wrapper::OnceCell => match method {
                            "get" | "get_mut" | "into_inner" | "take" | "get_or_try_init" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible])
                            }
                            "get_or_init" | "wait" => cur.pop_wrapper().map(|(_, r)| r),
                            "clone" => Some(cur),
                            _ => None,
                        },
                        Wrapper::Collection => match method {
                            "iter" | "iter_mut" | "into_iter" | "drain" => {
                                cur.replace_top_wrapper(&[Wrapper::Iter])
                            }
                            "get" | "get_mut" | "first" | "first_mut" | "last" | "last_mut"
                            | "pop" | "pop_front" | "pop_back" | "peek" | "peek_mut" | "front"
                            | "front_mut" | "back" | "back_mut" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible])
                            }
                            "remove" | "swap_remove" => cur.pop_wrapper().map(|(_, r)| r),
                            "clone" | "to_vec" | "as_slice" | "as_mut_slice" | "to_owned"
                            | "into_boxed_slice" => Some(cur),
                            "windows" | "chunks" | "chunks_mut" | "chunks_exact"
                            | "chunks_exact_mut" | "rchunks" | "rchunks_mut" => {
                                cur.push_wrapper(Wrapper::Iter)
                            }
                            _ => None,
                        },
                        Wrapper::Set => match method {
                            "iter" | "into_iter" | "drain" => {
                                cur.replace_top_wrapper(&[Wrapper::Iter])
                            }
                            "get" | "take" | "first" | "last" | "pop_first" | "pop_last" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible])
                            }
                            "clone" => Some(cur),
                            _ => None,
                        },
                        Wrapper::Map => match method {
                            "get" | "get_mut" | "remove" => {
                                let next = cur.clear_key();
                                (!next.is_empty_external())
                                    .then(|| next.replace_top_wrapper(&[Wrapper::Fallible]))
                                    .flatten()
                            }
                            "get_key_value" | "remove_entry" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::MapPair])
                            }
                            "entry" => {
                                let next = cur.clear_key();
                                (!next.is_empty_external())
                                    .then(|| next.replace_top_wrapper(&[Wrapper::MapEntry]))
                                    .flatten()
                            }
                            "values" | "values_mut" | "into_values" => {
                                let next = cur.clear_key();
                                (!next.is_empty_external())
                                    .then(|| next.replace_top_wrapper(&[Wrapper::Iter]))
                                    .flatten()
                            }
                            "keys" | "into_keys" => cur.take_key()?.push_wrapper(Wrapper::Iter),
                            "iter" | "iter_mut" | "into_iter" | "drain" => {
                                cur.replace_top_wrapper(&[Wrapper::MapIter])
                            }
                            "clone" => Some(cur),
                            _ => None,
                        },
                        Wrapper::MapEntry => match method {
                            "or_insert" | "or_insert_with" | "or_insert_with_key"
                            | "or_default" => {
                                let (_, val) = cur.clear_key().pop_wrapper()?;
                                (!val.is_empty_external()).then_some(val)
                            }
                            "and_modify" => Some(cur),
                            _ => None,
                        },
                        Wrapper::Iter => match method {
                            "next" | "next_back" | "last" | "nth" | "find" | "min" | "max"
                            | "min_by" | "max_by" | "min_by_key" | "max_by_key" | "peek"
                            | "peek_mut" => cur.replace_top_wrapper(&[Wrapper::Fallible]),
                            "into_iter" | "rev" | "skip" | "take" | "step_by" | "cloned"
                            | "copied" | "peekable" | "fuse" | "cycle" | "filter"
                            | "take_while" | "skip_while" | "inspect" | "chain" | "by_ref" => {
                                Some(cur)
                            }
                            "enumerate" => cur.replace_top_wrapper(&[Wrapper::EnumerateIter]),
                            "collect" => cur.replace_top_wrapper(&[Wrapper::Collection]),
                            "flatten" => {
                                if matches!(
                                    cur.wrappers().get(1),
                                    Some(
                                        Wrapper::Collection
                                            | Wrapper::Set
                                            | Wrapper::Fallible
                                            | Wrapper::Iter
                                    )
                                ) {
                                    let (_, rest) = cur.pop_wrapper()?;
                                    rest.replace_top_wrapper(&[Wrapper::Iter])
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        },
                        Wrapper::MapIter => match method {
                            "into_iter" | "rev" | "skip" | "take" | "step_by" | "cloned"
                            | "copied" | "peekable" | "fuse" | "filter" | "take_while"
                            | "skip_while" | "inspect" | "by_ref" => Some(cur),
                            "next" | "next_back" | "last" | "nth" | "find" => {
                                cur.replace_top_wrapper(&[Wrapper::Fallible, Wrapper::MapPair])
                            }
                            "collect" => cur.replace_top_wrapper(&[Wrapper::Map]),
                            _ => None,
                        },
                        Wrapper::EnumerateIter => match method {
                            "into_iter" | "rev" | "skip" | "take" | "step_by" | "peekable"
                            | "fuse" | "filter" | "take_while" | "skip_while" | "inspect"
                            | "by_ref" => Some(cur),
                            _ => None,
                        },
                        Wrapper::MapPair => None,
                        w if w.is_auto_deref() => match apply_auto_deref_method(w, cur, method) {
                            AutoDerefStep::Handled(result) => result,
                            AutoDerefStep::Deref(inner) => {
                                self.apply_step(unit, module, from, inner, step, depth + 1)
                            }
                        },
                        _ => None,
                    };
                }
                match cur {
                    EvalType::Workspace {
                        def_id,
                        extra_traits,
                        ..
                    } => {
                        let matches = self.lookup_method_with_traits(def_id, &extra_traits, method);
                        if !matches.is_empty() {
                            return self.resolve_call_return(&matches);
                        }
                        if depth < ALIAS_HOPS
                            && let Some(next) = self.expand_alias_once(def_id)
                        {
                            return self.apply_step(unit, module, from, next, step, depth + 1);
                        }
                        (method == "clone").then_some(EvalType::Workspace {
                            def_id,
                            extra_traits,
                            wrappers: Vec::new(),
                            key: None,
                            err: None,
                            is_async: false,
                        })
                    }
                    EvalType::External {
                        namespace,
                        module: ext_module,
                        path,
                        ..
                    } => {
                        if path.is_empty() {
                            return None;
                        }
                        let mut full = Vec::with_capacity(path.len() + 1);
                        full.extend_from_slice(&path);
                        full.push(method);
                        if let Some(ids) =
                            self.resolve_path(namespace, &ext_module, None, &full, IMPORT_HOPS, 0)
                        {
                            return self.resolve_call_return(ids);
                        }
                        (method == "clone").then_some(EvalType::External {
                            namespace,
                            module: ext_module,
                            path,
                            wrappers: Vec::new(),
                            key: None,
                            err: None,
                            is_async: false,
                        })
                    }
                    EvalType::Pair { .. } => None,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_method_on_eval(
        &self,
        unit: &'a Unit,
        module: &[&'a str],
        from: Option<usize>,
        reference: &'a Reference,
        mut eval: EvalType<'a>,
        method: &'a str,
        resolved: &mut Vec<(usize, Kind, bool)>,
    ) {
        for _ in 0..=(ALIAS_HOPS + MAX_WRAPPERS + 1) {
            if eval.is_async() || matches!(eval, EvalType::Pair { .. }) {
                return;
            }
            if let Some(&top) = eval.wrappers().first() {
                if let Some(outer_name) = top.outer_type_name()
                    && let Some(ids) = self.resolve_path(
                        unit.namespace(),
                        module,
                        from,
                        &[outer_name, method],
                        IMPORT_HOPS,
                        0,
                    )
                {
                    let inferred = ids.len() > 1;
                    resolved.extend(ids.iter().map(|&id| (id, reference.kind, inferred)));
                    return;
                }
                if !top.is_auto_deref() {
                    return;
                }
                if is_wrapper_own_method(top, method) {
                    return;
                }
                let Some((_, inner)) = eval.pop_wrapper() else {
                    return;
                };
                eval = inner;
                continue;
            }
            match eval {
                EvalType::Workspace {
                    def_id,
                    extra_traits,
                    ..
                } => {
                    let matches = self.lookup_method_with_traits(def_id, &extra_traits, method);
                    if !matches.is_empty() {
                        let inferred = matches.len() > 1;
                        resolved
                            .extend(matches.into_iter().map(|id| (id, reference.kind, inferred)));
                        return;
                    }
                    if let Some(next) = self.expand_alias_once(def_id) {
                        eval = next;
                        continue;
                    }
                    return;
                }
                EvalType::External {
                    namespace,
                    module: ext_module,
                    path,
                    ..
                } => {
                    if path.is_empty() {
                        return;
                    }
                    let mut full = Vec::with_capacity(path.len() + 1);
                    full.extend_from_slice(&path);
                    full.push(method);
                    let found = self
                        .resolve_path(namespace, &ext_module, None, &full, IMPORT_HOPS, 0)
                        .or_else(|| {
                            ((namespace, ext_module.as_slice()) != (unit.namespace(), module))
                                .then(|| {
                                    self.resolve_path(
                                        unit.namespace(),
                                        module,
                                        from,
                                        &full,
                                        IMPORT_HOPS,
                                        0,
                                    )
                                })
                                .flatten()
                        });
                    if let Some(ids) = found {
                        let inferred = ids.len() > 1;
                        resolved.extend(ids.iter().map(|&id| (id, reference.kind, inferred)));
                        return;
                    }
                    if path
                        .last()
                        .is_some_and(|owner| may_deref_to_workspace_type(owner))
                    {
                        self.resolve_by_method_name(unit, from, reference, method, resolved);
                    }
                    return;
                }
                EvalType::Pair { .. } => return,
            }
        }
    }

    fn lock_flavor(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        name: &str,
    ) -> LockFlavor {
        let Some(bindings) = self
            .imports
            .get(&namespace)
            .and_then(|table| table.get(module))
        else {
            return LockFlavor::Std;
        };
        let mut saw_parking_lot = false;
        let mut saw_tokio = false;
        for binding in bindings
            .iter()
            .filter(|b| b.from.is_none() || b.from == from)
        {
            let matches_name = match binding.import.alias.as_deref() {
                Some(alias) => alias == name,
                None => true,
            };
            if !matches_name {
                continue;
            }
            match binding.import.path.first().map(String::as_str) {
                Some("parking_lot") => saw_parking_lot = true,
                Some("tokio") => saw_tokio = true,
                Some("std") if binding.import.alias.as_deref() == Some(name) => {
                    return LockFlavor::Std;
                }
                _ => {}
            }
        }
        match (saw_parking_lot, saw_tokio) {
            (true, false) => LockFlavor::ParkingLot,
            (false, true) => LockFlavor::Tokio,
            _ => LockFlavor::Std,
        }
    }

    fn upgrade_lock_wrapper(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        wrapper: Wrapper,
    ) -> Wrapper {
        match wrapper {
            Wrapper::Mutex => match self.lock_flavor(namespace, module, from, "Mutex") {
                LockFlavor::ParkingLot => Wrapper::DirectMutex,
                LockFlavor::Tokio => Wrapper::AsyncMutex,
                LockFlavor::Std => Wrapper::Mutex,
            },
            Wrapper::RwLock => match self.lock_flavor(namespace, module, from, "RwLock") {
                LockFlavor::ParkingLot => Wrapper::DirectRwLock,
                LockFlavor::Tokio => Wrapper::AsyncRwLock,
                LockFlavor::Std => Wrapper::RwLock,
            },
            other => other,
        }
    }

    fn upgrade_lock_wrappers(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        wrappers: &[Wrapper],
    ) -> Vec<Wrapper> {
        wrappers
            .iter()
            .map(|&w| self.upgrade_lock_wrapper(namespace, module, from, w))
            .collect()
    }

    fn pat_name_matches_struct(
        &self,
        unit: &Unit,
        module: &[&'a str],
        from: Option<usize>,
        pat_name: &'a str,
        def_id: usize,
    ) -> bool {
        if self.def_path[def_id].last().copied() == Some(pat_name) {
            return true;
        }
        let Some([id]) =
            self.resolve_path(unit.namespace(), module, from, &[pat_name], IMPORT_HOPS, 0)
        else {
            return false;
        };
        matches!(
            self.peel_aliases(EvalType::workspace(*id)),
            EvalType::Workspace {
                def_id: resolved,
                wrappers,
                is_async: false,
                ..
            } if resolved == def_id && wrappers.is_empty()
        )
    }

    fn resolve_type_ref(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        ty: &'a TypeRef,
    ) -> Option<EvalType<'a>> {
        let wrappers = self.upgrade_lock_wrappers(namespace, module, from, &ty.wrappers);
        let key = ty
            .key
            .as_deref()
            .and_then(|k| self.resolve_type_ref(namespace, module, from, k))
            .map(Box::new);
        let err = ty
            .err
            .as_deref()
            .and_then(|e| self.resolve_type_ref(namespace, module, from, e))
            .map(Box::new);
        let mut resolved_bounds = Vec::new();
        for bound in &ty.bounds {
            if bound.is_empty() {
                continue;
            }
            let bslices: Vec<&'a str> = bound.iter().map(String::as_str).collect();
            if let Some(ids) = self.resolve_path(namespace, module, from, &bslices, IMPORT_HOPS, 0)
            {
                for &id in ids {
                    if self.definitions[id].kind == "trait" && !resolved_bounds.contains(&id) {
                        resolved_bounds.push(id);
                    }
                }
            }
        }
        if ty.path.is_empty() {
            if let Some((&first, rest)) = resolved_bounds.split_first() {
                return Some(EvalType::Workspace {
                    def_id: first,
                    extra_traits: rest.to_vec(),
                    wrappers,
                    key,
                    err,
                    is_async: ty.is_async,
                });
            }
            return (key.is_some() || err.is_some()).then(|| EvalType::External {
                namespace,
                module: module.to_vec(),
                path: Vec::new(),
                wrappers,
                key,
                err,
                is_async: ty.is_async,
            });
        }
        let slices: Vec<&'a str> = ty.path.iter().map(String::as_str).collect();
        self.resolve_type_slices(
            namespace,
            module,
            from,
            slices,
            wrappers,
            key,
            err,
            resolved_bounds,
            ty.is_async,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_type_slices(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        slices: Vec<&'a str>,
        wrappers: Vec<Wrapper>,
        key: Option<Box<EvalType<'a>>>,
        err: Option<Box<EvalType<'a>>>,
        resolved_bounds: Vec<usize>,
        is_async: bool,
    ) -> Option<EvalType<'a>> {
        match self.resolve_path(namespace, module, from, &slices, IMPORT_HOPS, 0) {
            Some([id]) => matches!(
                self.definitions[*id].kind.as_str(),
                "struct" | "enum" | "union" | "trait" | "type" | "associated type"
            )
            .then(|| {
                let extra_traits = resolved_bounds
                    .into_iter()
                    .filter(|&tid| tid != *id)
                    .collect();
                EvalType::Workspace {
                    def_id: *id,
                    extra_traits,
                    wrappers,
                    key,
                    err,
                    is_async,
                }
            }),
            Some(_) => None,
            None => {
                if let Some((&first, rest)) = resolved_bounds.split_first() {
                    return Some(EvalType::Workspace {
                        def_id: first,
                        extra_traits: rest.to_vec(),
                        wrappers,
                        key,
                        err,
                        is_async,
                    });
                }
                Some(EvalType::External {
                    namespace,
                    module: module.to_vec(),
                    path: slices,
                    wrappers,
                    key,
                    err,
                    is_async,
                })
            }
        }
    }

    fn expand_alias_once(&self, def_id: usize) -> Option<EvalType<'a>> {
        if !matches!(
            self.definitions[def_id].kind.as_str(),
            "type" | "associated type"
        ) {
            return None;
        }
        let ty = self.def_returns.get(def_id).copied().flatten()?;
        self.resolve_type_ref(
            self.def_namespace[def_id],
            self.def_module(def_id),
            None,
            ty,
        )
    }

    fn peel_aliases(&self, mut ty: EvalType<'a>) -> EvalType<'a> {
        for _ in 0..ALIAS_HOPS {
            let EvalType::Workspace {
                def_id,
                extra_traits,
                wrappers,
                key,
                err,
                is_async,
            } = ty
            else {
                break;
            };
            let Some(next) = self.expand_alias_once(def_id) else {
                ty = EvalType::Workspace {
                    def_id,
                    extra_traits,
                    wrappers,
                    key,
                    err,
                    is_async,
                };
                break;
            };
            let combined_async = is_async || next.is_async();
            match next {
                EvalType::Workspace {
                    def_id: next_id,
                    extra_traits: mut next_traits,
                    wrappers: next_wrappers,
                    key: next_key,
                    err: next_err,
                    ..
                } => {
                    let mut combined = wrappers;
                    for w in next_wrappers {
                        if combined.len() < MAX_WRAPPERS {
                            combined.push(w);
                        }
                    }
                    for tid in extra_traits {
                        if tid != next_id && !next_traits.contains(&tid) {
                            next_traits.push(tid);
                        }
                    }
                    ty = EvalType::Workspace {
                        def_id: next_id,
                        extra_traits: next_traits,
                        wrappers: combined,
                        key: key.or(next_key),
                        err: err.or(next_err),
                        is_async: combined_async,
                    };
                }
                EvalType::External {
                    namespace,
                    module,
                    path,
                    wrappers: next_wrappers,
                    key: next_key,
                    err: next_err,
                    ..
                } => {
                    let mut combined = wrappers;
                    for w in next_wrappers {
                        if combined.len() < MAX_WRAPPERS {
                            combined.push(w);
                        }
                    }
                    ty = EvalType::External {
                        namespace,
                        module,
                        path,
                        wrappers: combined,
                        key: key.or(next_key),
                        err: err.or(next_err),
                        is_async: combined_async,
                    };
                }
                EvalType::Pair { .. } => {
                    ty = next;
                    break;
                }
            }
        }
        ty
    }

    fn lookup_method_on_def(&self, def_id: usize, method: &'a str) -> Option<&[usize]> {
        self.exact(
            self.def_namespace[def_id],
            &self.def_path[def_id],
            &[method],
        )
    }

    /// Resolves `method` on `def_id`, checking direct members first and then
    /// workspace traits (supertraits of `def_id`, `extra_traits`, or workspace
    /// traits implemented by concrete type `def_id`).
    fn lookup_method_with_traits(
        &self,
        def_id: usize,
        extra_traits: &[usize],
        method: &'a str,
    ) -> Vec<usize> {
        if let Some(ids) = self.lookup_method_on_def(def_id, method) {
            return ids.to_vec();
        }
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        if self.definitions[def_id].kind == "trait" {
            visited.insert(def_id);
            if let Some(supers) = self.trait_supertraits.get(&def_id) {
                for &sid in supers {
                    if visited.insert(sid) {
                        queue.push_back(sid);
                    }
                }
            }
        } else if let Some(impl_traits) = self.type_traits.get(&def_id) {
            for &tid in impl_traits {
                if visited.insert(tid) {
                    queue.push_back(tid);
                }
            }
        }
        for &tid in extra_traits {
            if visited.insert(tid) {
                queue.push_back(tid);
            }
        }
        let mut matches = Vec::new();
        let mut steps = 0usize;
        while let Some(tid) = queue.pop_front() {
            if steps >= 16 {
                break;
            }
            steps += 1;
            if let Some(ids) = self.lookup_method_on_def(tid, method) {
                for &id in ids {
                    if !matches.contains(&id) {
                        matches.push(id);
                    }
                }
            }
            if let Some(supers) = self.trait_supertraits.get(&tid) {
                for &sid in supers {
                    if visited.insert(sid) {
                        queue.push_back(sid);
                    }
                }
            }
        }
        matches
    }

    fn resolve_call_return(&self, ids: &[usize]) -> Option<EvalType<'a>> {
        let mut agreed: Option<EvalType<'a>> = None;
        for &id in ids {
            let eval = match self.definitions[id].kind.as_str() {
                "function" | "method" => {
                    let ty = self.def_returns.get(id).copied().flatten()?;
                    self.resolve_type_ref(self.def_namespace[id], self.def_module(id), None, ty)?
                }
                "struct" | "union" => EvalType::workspace(id),
                _ => return None,
            };
            match &agreed {
                Some(prev) if prev != &eval => return None,
                None => agreed = Some(eval),
                Some(_) => {}
            }
        }
        agreed
    }

    fn lookup_value_path(
        &self,
        unit: &Unit,
        module: &[&'a str],
        from: Option<usize>,
        path: &[&'a str],
    ) -> Option<&[usize]> {
        let namespace = unit.namespace();
        if let Some(from) = from
            && path.len() == 1
        {
            let definition = &self.definitions[from];
            let mut scope: Vec<&'a str> = definition.qualified.split("::").skip(1).collect();
            if definition.kind == "function"
                && let Some(ids) = self.exact(namespace, &scope, path)
            {
                return Some(ids);
            }
            if scope.pop().is_some()
                && scope.len() > module.len()
                && let Some(ids) = self.exact(namespace, &scope, path)
            {
                return Some(ids);
            }
        }
        self.resolve_path(namespace, module, from, path, IMPORT_HOPS, 0)
    }

    /// Links a method call whose receiver type is unknown to the one reachable
    /// method of that name, as a possible call.
    fn resolve_by_method_name(
        &self,
        unit: &'a Unit,
        from: Option<usize>,
        reference: &'a Reference,
        name: &str,
        resolved: &mut Vec<(usize, Kind, bool)>,
    ) {
        // Ubiquitous Rust standard-library method names on untyped receivers
        // (such as `Iterator::next`, `len`, `get`, `push`) almost always call
        // stdlib rather than a local method that happens to share the name.
        // Calls with a known receiver type (`self.next()`, `req.next()`) have
        // `inferred_receiver == false` and still resolve normally.
        if is_std_inferred_method(name) {
            return;
        }
        let candidates = self
            .by_name
            .get(name)
            .copied()
            .into_iter()
            .flatten()
            .copied()
            .filter(|&id| self.definitions[id].kind == "method" && self.reaches(unit, id));
        // A method that calls its own name on a value of unknown type most
        // often forwards to another type, as `alloc` does with
        // `System.alloc(layout)`. A call through `self` already resolved.
        if let Some(id) = unique(candidates).filter(|&id| Some(id) != from) {
            resolved.push((id, reference.kind, true));
        }
    }

    fn lookup(
        &self,
        unit: &Unit,
        module: &[&'a str],
        from: Option<usize>,
        reference: &Reference,
        path: &[&'a str],
    ) -> Option<&[usize]> {
        let namespace = unit.namespace();
        if let Some(from) = from
            && reference.kind != Kind::Import
            && path.len() == 1
        {
            let definition = &self.definitions[from];
            let mut scope: Vec<&'a str> = definition.qualified.split("::").skip(1).collect();
            if definition.kind == "function"
                && let Some(ids) = self.exact(namespace, &scope, path)
            {
                return Some(ids);
            }
            if scope.pop().is_some()
                && scope.len() > module.len()
                && let Some(ids) = self.exact(namespace, &scope, path)
            {
                return Some(ids);
            }
        }
        let hops = if reference.kind == Kind::Import {
            0
        } else {
            IMPORT_HOPS
        };
        self.resolve_path(namespace, module, from, path, hops, 0)
    }

    fn exact(&self, namespace: usize, module: &[&'a str], path: &[&'a str]) -> Option<&[usize]> {
        let table = self.precise.get(&namespace)?;
        if module.is_empty() {
            return table.get(path).map(Vec::as_slice);
        }
        if path.is_empty() {
            return table.get(module).map(Vec::as_slice);
        }
        let mut key = Vec::with_capacity(module.len() + path.len());
        key.extend_from_slice(module);
        key.extend_from_slice(path);
        table.get(key.as_slice()).map(Vec::as_slice)
    }

    fn resolve_path(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        path: &[&'a str],
        hops: u8,
        depth: usize,
    ) -> Option<&[usize]> {
        let (&first, rest) = path.split_first()?;
        if depth >= 12 {
            return None;
        }
        match first {
            "crate" => return self.resolve_path(namespace, &[], None, rest, hops, depth + 1),
            "self" => {
                return self.resolve_path(namespace, module, None, rest, hops, depth + 1);
            }
            "super" => {
                return self.resolve_path(
                    namespace,
                    module.split_last()?.1,
                    None,
                    rest,
                    hops,
                    depth + 1,
                );
            }
            _ => {}
        }
        if let Some(ids) = self.exact(namespace, module, path) {
            return Some(ids);
        }
        if hops > 0
            && let Some(ids) = self.through_imports(namespace, module, from, path, hops, depth)
        {
            return Some(ids);
        }
        // An import that binds the first segment shadows any crate of that name,
        // as `use upstream_ctrlc as ctrlc;` does for the local `ctrlc` crate.
        if hops > 0 && self.binds(namespace, module, from, first, hops) {
            return None;
        }
        // A path through a module reaches what that module imports, as
        // `pub use base::text::human_bytes;` in `history` makes
        // `history::human_bytes` name it, and `pub use base::Thing;` or
        // `pub use base::text;` makes `history::Thing::build` and
        // `history::text::human_bytes` reach it too. A named import there is
        // followed even with no hops left, as Rust refuses named imports in a
        // cycle. Entering the module spends a hop for globs, and each glob one
        // more, so globs that import each other stop. A module that imports the
        // name from two paths, as `#[cfg]` twins do, is not entered, so each
        // step follows at most one named import.
        for split in (1..path.len()).rev() {
            let (prefix, tail) = path.split_at(split);
            let inner: Vec<&'a str> = module.iter().chain(prefix).copied().collect();
            if self
                .imports
                .get(&namespace)
                .is_some_and(|table| table.contains_key(&inner))
                && self.imports_once(namespace, &inner, tail[0])
                && let Some(ids) = self.through_imports(
                    namespace,
                    &inner,
                    None,
                    tail,
                    hops.saturating_sub(1),
                    depth,
                )
            {
                return Some(ids);
            }
        }
        let target = self.targets.get(namespace)?;
        let library = match target.dependencies.get(first) {
            // A path dependency reaches the library in the directory it names.
            Some(Dependency::Path(directory)) => *self.libraries.get(directory.as_str())?,
            Some(Dependency::Inherited) => {
                unique(self.libraries.values().copied().filter(|&id| {
                    let library = &self.targets[id];
                    library.name == first || library.package == first
                }))?
            }
            // A registry or git dependency is external, whatever its package name.
            Some(Dependency::External) => return None,
            // Binaries, tests, examples and benches reach their own package's library.
            None => {
                let id = *self.libraries.get(target.directory.as_str())?;
                let library = &self.targets[id];
                (library.name == first || library.package == first).then_some(id)?
            }
        };
        self.resolve_path(library, &[], None, rest, IMPORT_HOPS, depth + 1)
    }

    /// Resolves `path` through the imports of `module` that a reference in
    /// `from` sees: a named import or rename of its first segment, which spends
    /// every hop left, or, while hops remain, a glob, which spends one. Nothing
    /// when two imports reach different definitions.
    fn through_imports(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        path: &[&'a str],
        hops: u8,
        depth: usize,
    ) -> Option<&[usize]> {
        let (&first, rest) = path.split_first()?;
        let bindings = self
            .imports
            .get(&namespace)
            .and_then(|table| table.get(module))?;
        let mut found: Option<&[usize]> = None;
        // `#[cfg]` twins that import the same path are followed once.
        let mut tried: Vec<(&Option<String>, &[String])> = Vec::new();
        for binding in bindings
            .iter()
            .filter(|binding| binding.from.is_none() || binding.from == from)
        {
            let (expanded, hops) = match &binding.import.alias {
                Some(alias) if alias == first => (joined_slices(&binding.import.path, rest), 0),
                None if hops > 0 => (joined_slices(&binding.import.path, path), hops - 1),
                _ => continue,
            };
            let key = (&binding.import.alias, binding.import.path.as_slice());
            if tried.contains(&key) {
                continue;
            }
            tried.push(key);
            if let Some(ids) =
                self.resolve_path(namespace, module, from, &expanded, hops, depth + 1)
            {
                match found {
                    Some(previous) if previous != ids => return None,
                    _ => found = Some(ids),
                }
            }
        }
        found
    }

    /// Whether `module` imports `name`, if at all, from one path only.
    fn imports_once(&self, namespace: usize, module: &[&'a str], name: &str) -> bool {
        let Some(bindings) = self
            .imports
            .get(&namespace)
            .and_then(|table| table.get(module))
        else {
            return true;
        };
        let mut paths = bindings
            .iter()
            .filter(|binding| {
                binding.from.is_none() && binding.import.alias.as_deref() == Some(name)
            })
            .map(|binding| &binding.import.path);
        let first = paths.next();
        paths.all(|path| Some(path) == first)
    }

    /// Whether an import in `module` binds `name`: a named import or rename, or
    /// a glob of a module of the same crate that binds it, such as `use super::*`
    /// below `use upstream_ctrlc as ctrlc;`. Globs spend hops as in `resolve_path`.
    fn binds(
        &self,
        namespace: usize,
        module: &[&'a str],
        from: Option<usize>,
        name: &str,
        hops: u8,
    ) -> bool {
        let Some(bindings) = self
            .imports
            .get(&namespace)
            .and_then(|table| table.get(module))
        else {
            return false;
        };
        bindings
            .iter()
            .filter(|binding| binding.from.is_none() || binding.from == from)
            .any(|binding| match &binding.import.alias {
                Some(alias) => alias == name,
                None => {
                    hops > 1
                        && local_module(module, &binding.import.path).is_some_and(|source| {
                            source.as_slice() != module
                                && self.binds(namespace, &source, None, name, hops - 1)
                        })
                }
            })
    }
}

/// Applies a standard `Option<T>` / `Result<T, E>` method step when the
/// outermost wrapper is `Wrapper::Fallible`.
fn apply_fallible_method<'a>(cur: EvalType<'a>, method: &str) -> Option<EvalType<'a>> {
    match method {
        "unwrap"
        | "expect"
        | "unwrap_or"
        | "unwrap_or_else"
        | "unwrap_or_default"
        | "unwrap_unchecked"
        | "get_or_insert"
        | "get_or_insert_with"
        | "get_or_insert_default"
        | "insert" => {
            let (_, rest) = cur.clear_err().pop_wrapper()?;
            (!rest.is_empty_external()).then_some(rest)
        }
        "unwrap_err" | "expect_err" => cur.take_err(),
        "err" => cur.take_err()?.push_wrapper(Wrapper::Fallible),
        "ok" | "context" | "with_context" | "map_err" => {
            let next = cur.clear_err();
            (!next.is_empty_external()).then_some(next)
        }
        "as_deref" | "as_deref_mut" => {
            if cur.wrappers().get(1).is_some_and(|w| w.is_auto_deref()) {
                let (_, rest) = cur.pop_wrapper()?;
                let (_, inner) = rest.pop_wrapper()?;
                inner.push_wrapper(Wrapper::Fallible)
            } else {
                Some(cur)
            }
        }
        "flatten" if cur.wrappers().get(1) == Some(&Wrapper::Fallible) => {
            let (_, rest) = cur.clear_err().pop_wrapper()?;
            (!rest.is_empty_external()).then_some(rest)
        }
        "transpose" if cur.wrappers().get(1) == Some(&Wrapper::Fallible) => Some(cur.clear_err()),
        "iter" | "iter_mut" | "into_iter" => {
            let next = cur.clear_err();
            (!next.is_empty_external())
                .then(|| next.replace_top_wrapper(&[Wrapper::Iter]))
                .flatten()
        }
        "inspect" | "inspect_err" | "as_ref" | "as_mut" | "cloned" | "copied" | "ok_or"
        | "ok_or_else" | "or" | "or_else" | "filter" | "take" | "replace" | "clone" => Some(cur),
        _ => None,
    }
}

enum AutoDerefStep<'a> {
    Handled(Option<EvalType<'a>>),
    Deref(EvalType<'a>),
}

fn apply_auto_deref_method<'a>(
    wrapper: Wrapper,
    cur: EvalType<'a>,
    method: &str,
) -> AutoDerefStep<'a> {
    match wrapper {
        Wrapper::Box => match method {
            "clone" => AutoDerefStep::Handled(Some(cur)),
            "deref" | "deref_mut" | "as_ref" | "as_mut" | "as_deref" | "as_deref_mut"
            | "into_inner" | "leak" => AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r)),
            "into_pin" => AutoDerefStep::Handled(cur.push_wrapper(Wrapper::Pin)),
            "into_raw" | "downcast" | "downcast_ref" | "downcast_mut" => {
                AutoDerefStep::Handled(None)
            }
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        Wrapper::Arc | Wrapper::Rc => match method {
            "clone" => AutoDerefStep::Handled(Some(cur)),
            "deref" | "as_ref" | "make_mut" => {
                AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r))
            }
            "try_unwrap" | "into_inner" | "get_mut" => {
                AutoDerefStep::Handled(cur.replace_top_wrapper(&[Wrapper::Fallible]))
            }
            "strong_count" | "weak_count" | "downgrade" | "ptr_eq" | "into_raw" | "as_ptr"
            | "downcast" => AutoDerefStep::Handled(None),
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        Wrapper::Pin => match method {
            "clone" | "as_ref" | "as_mut" => AutoDerefStep::Handled(Some(cur)),
            "deref" | "deref_mut" | "into_inner" | "get_ref" | "get_mut" => {
                AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r))
            }
            "set" => AutoDerefStep::Handled(None),
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        Wrapper::Cow => match method {
            "clone" => AutoDerefStep::Handled(Some(cur)),
            "deref" | "as_ref" | "to_mut" | "into_owned" | "to_owned" => {
                AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r))
            }
            "is_borrowed" | "is_owned" => AutoDerefStep::Handled(None),
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        Wrapper::ManuallyDrop => match method {
            "clone" => AutoDerefStep::Handled(Some(cur)),
            "deref" | "deref_mut" | "into_inner" | "take" => {
                AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r))
            }
            "drop" => AutoDerefStep::Handled(None),
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        Wrapper::Guard => match method {
            "deref" | "deref_mut" | "as_ref" | "as_mut" => {
                AutoDerefStep::Handled(cur.pop_wrapper().map(|(_, r)| r))
            }
            _ => match cur.pop_wrapper() {
                Some((_, inner)) => AutoDerefStep::Deref(inner),
                None => AutoDerefStep::Handled(None),
            },
        },
        _ => AutoDerefStep::Handled(None),
    }
}

/// Well-known stdlib methods implemented directly on an auto-Deref wrapper
/// itself, which must NOT be redirected to an inner type's method of the same name.
fn is_wrapper_own_method(wrapper: Wrapper, method: &str) -> bool {
    match wrapper {
        Wrapper::Box => matches!(
            method,
            "clone"
                | "clone_from"
                | "as_ref"
                | "as_mut"
                | "deref"
                | "deref_mut"
                | "borrow"
                | "borrow_mut"
                | "into_raw"
                | "leak"
                | "into_pin"
                | "into_inner"
                | "pin"
                | "downcast"
                | "downcast_ref"
                | "downcast_mut"
        ),
        Wrapper::Arc | Wrapper::Rc => matches!(
            method,
            "clone"
                | "clone_from"
                | "as_ref"
                | "deref"
                | "borrow"
                | "strong_count"
                | "weak_count"
                | "downgrade"
                | "ptr_eq"
                | "try_unwrap"
                | "into_inner"
                | "get_mut"
                | "make_mut"
                | "into_raw"
                | "as_ptr"
                | "downcast"
                | "pin"
        ),
        Wrapper::Pin => matches!(
            method,
            "as_ref"
                | "as_mut"
                | "deref"
                | "deref_mut"
                | "into_inner"
                | "get_ref"
                | "get_mut"
                | "set"
                | "clone"
        ),
        Wrapper::Cow => matches!(
            method,
            "clone"
                | "clone_from"
                | "as_ref"
                | "deref"
                | "borrow"
                | "to_mut"
                | "into_owned"
                | "to_owned"
                | "is_borrowed"
                | "is_owned"
        ),
        Wrapper::ManuallyDrop => matches!(
            method,
            "deref" | "deref_mut" | "into_inner" | "take" | "drop" | "clone"
        ),
        Wrapper::Guard => matches!(
            method,
            "deref" | "deref_mut" | "as_ref" | "as_mut" | "borrow" | "borrow_mut"
        ),
        _ => false,
    }
}

fn wrappers_compatible_for_param(expected: Wrapper, actual: Wrapper) -> bool {
    if expected == actual {
        return true;
    }
    matches!(
        (expected, actual),
        (
            Wrapper::Mutex | Wrapper::DirectMutex | Wrapper::AsyncMutex,
            Wrapper::Mutex | Wrapper::DirectMutex | Wrapper::AsyncMutex
        ) | (
            Wrapper::RwLock | Wrapper::DirectRwLock | Wrapper::AsyncRwLock,
            Wrapper::RwLock | Wrapper::DirectRwLock | Wrapper::AsyncRwLock
        )
    )
}

/// A declared receiver type that can deref to a workspace type: a smart
/// pointer, or a generic parameter, named by convention with one capital letter
/// and optional digits.
fn may_deref_to_workspace_type(owner: &str) -> bool {
    let mut chars = owner.chars();
    matches!(owner, "Box" | "Rc" | "Arc")
        || (chars.next().is_some_and(|c| c.is_ascii_uppercase())
            && chars.all(|c| c.is_ascii_digit()))
}

/// The module of the same crate that an import path starting with `crate`,
/// `self` or `super` names.
/// Common Rust standard-library trait and collection method names that should not
/// be guessed to point at an unrelated local method when the receiver type is
/// unknown.
fn is_std_inferred_method(name: &str) -> bool {
    matches!(
        name,
        "next"
            | "next_back"
            | "peek"
            | "peekable"
            | "iter"
            | "iter_mut"
            | "into_iter"
            | "map"
            | "filter"
            | "filter_map"
            | "flat_map"
            | "flatten"
            | "collect"
            | "fold"
            | "try_fold"
            | "for_each"
            | "any"
            | "all"
            | "find"
            | "find_map"
            | "position"
            | "rposition"
            | "count"
            | "take"
            | "take_while"
            | "skip"
            | "skip_while"
            | "enumerate"
            | "zip"
            | "chain"
            | "rev"
            | "copied"
            | "cloned"
            | "fuse"
            | "nth"
            | "last"
            | "max"
            | "min"
            | "max_by"
            | "min_by"
            | "max_by_key"
            | "min_by_key"
            | "sum"
            | "product"
            | "partition"
            | "unzip"
            | "dedup"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_default"
            | "unwrap_or_else"
            | "unwrap_err"
            | "expect"
            | "expect_err"
            | "get_or_init"
            | "get_or_try_init"
            | "get_or_insert"
            | "get_or_insert_with"
            | "get_or_insert_default"
            | "or_insert"
            | "or_insert_with"
            | "or_insert_with_key"
            | "or_default"
            | "and_modify"
            | "lock"
            | "try_lock"
            | "try_read"
            | "try_write"
            | "try_borrow"
            | "try_borrow_mut"
            | "into_inner"
            | "to_mut"
            | "ok"
            | "err"
            | "ok_or"
            | "ok_or_else"
            | "is_some"
            | "is_some_and"
            | "is_none"
            | "is_none_or"
            | "is_ok"
            | "is_err"
            | "and_then"
            | "or_else"
            | "map_or"
            | "map_or_else"
            | "as_ref"
            | "as_mut"
            | "as_deref"
            | "as_deref_mut"
            | "replace"
            | "transpose"
            | "context"
            | "with_context"
            | "clone"
            | "clone_from"
            | "default"
            | "from"
            | "into"
            | "try_from"
            | "try_into"
            | "eq"
            | "ne"
            | "cmp"
            | "partial_cmp"
            | "hash"
            | "fmt"
            | "drop"
            | "deref"
            | "deref_mut"
            | "borrow"
            | "borrow_mut"
            | "to_owned"
            | "to_string"
            | "as_str"
            | "as_bytes"
            | "as_slice"
            | "as_path"
            | "as_os_str"
            | "into_owned"
            | "into_bytes"
            | "into_string"
            | "len"
            | "is_empty"
            | "push"
            | "push_str"
            | "push_front"
            | "push_back"
            | "pop"
            | "pop_front"
            | "pop_back"
            | "get"
            | "get_mut"
            | "first"
            | "first_mut"
            | "last_mut"
            | "split_first"
            | "split_last"
            | "insert"
            | "remove"
            | "retain"
            | "clear"
            | "truncate"
            | "extend"
            | "append"
            | "drain"
            | "contains"
            | "contains_key"
            | "entry"
            | "keys"
            | "values"
            | "values_mut"
            | "sort"
            | "sort_by"
            | "sort_by_key"
            | "sort_unstable"
            | "binary_search"
            | "starts_with"
            | "ends_with"
            | "strip_prefix"
            | "strip_suffix"
            | "trim"
            | "trim_start"
            | "trim_end"
            | "trim_matches"
            | "trim_start_matches"
            | "trim_end_matches"
            | "split"
            | "split_once"
            | "rsplit"
            | "rsplit_once"
            | "split_whitespace"
            | "lines"
            | "chars"
            | "bytes"
            | "char_indices"
            | "to_lowercase"
            | "to_uppercase"
            | "to_ascii_lowercase"
            | "to_ascii_uppercase"
            | "repeat"
            | "join"
            | "parent"
            | "file_name"
            | "file_stem"
            | "extension"
            | "components"
            | "exists"
            | "is_file"
            | "is_dir"
            | "canonicalize"
            | "to_path_buf"
            | "to_string_lossy"
            | "display"
            | "read"
            | "read_to_end"
            | "read_to_string"
            | "write"
            | "write_all"
            | "flush"
            | "saturating_add"
            | "saturating_sub"
            | "saturating_mul"
            | "checked_add"
            | "checked_sub"
            | "saturating_div"
            | "div_ceil"
            | "clamp"
    )
}

fn local_module<'a>(module: &[&'a str], path: &'a [String]) -> Option<Vec<&'a str>> {
    let (first, mut rest) = path.split_first()?;
    let mut base = match first.as_str() {
        "crate" => Vec::new(),
        "self" => module.to_vec(),
        "super" => module.split_last()?.1.to_vec(),
        _ => return None,
    };
    while let Some((first, tail)) = rest.split_first()
        && first == "super"
    {
        base.pop()?;
        rest = tail;
    }
    base.extend(rest.iter().map(String::as_str));
    Some(base)
}

fn unique(mut items: impl Iterator<Item = usize>) -> Option<usize> {
    let first = items.next()?;
    items.all(|item| item == first).then_some(first)
}

/// Reads `.justless/index.bin` when `.justless/index.json` is present.
/// Removing `.justless/index.json` clears the cache so the next open rebuilds.
fn read_bin_if_active(bin_path: &Path, json_path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::metadata(json_path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open source index"),
    }
    match justless_core::text::read_regular(bin_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("open source index"),
    }
}

enum FastPathCheck {
    File(PathBuf, fs::Metadata),
    Skip,
    Unreadable(std::io::Error),
}

fn is_real_dir(meta: &fs::Metadata) -> bool {
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

fn is_real_file(meta: &fs::Metadata) -> bool {
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

/// Validates workspace-relative candidate files without calling `Path::canonicalize()`
/// on every file. Each ancestor directory under the canonical `workspace.root` is
/// verified via `fs::symlink_metadata` at most once and cached, then each file takes
/// a single `fs::symlink_metadata` call that both rejects symlinks/special files and
/// returns the metadata needed for `FileStamp` validation.
struct FastPathValidator<'a> {
    workspace: &'a Workspace,
    root_canonical: bool,
    /// Relative parent path -> `true` if verified as a real non-symlink directory
    /// chain under `workspace.root`, `false` if rejected.
    validated_dirs: HashMap<PathBuf, bool>,
}

impl<'a> FastPathValidator<'a> {
    fn new(workspace: &'a Workspace) -> Self {
        let root_canonical = workspace
            .root
            .canonicalize()
            .ok()
            .is_some_and(|canonical| canonical == workspace.root);
        let mut validated_dirs = HashMap::new();
        if root_canonical {
            validated_dirs.insert(PathBuf::new(), true);
        }
        Self {
            workspace,
            root_canonical,
            validated_dirs,
        }
    }

    fn validate_dir(&mut self, dir: &Path) -> bool {
        if let Some(&ok) = self.validated_dirs.get(dir) {
            return ok;
        }
        let mut rel = PathBuf::new();
        let mut full = self.workspace.root.clone();
        for part in dir.components() {
            rel.push(part);
            full.push(part);
            if let Some(&ok) = self.validated_dirs.get(&rel) {
                if !ok {
                    self.validated_dirs.insert(dir.to_path_buf(), false);
                    return false;
                }
                continue;
            }
            let ok = fs::symlink_metadata(&full).is_ok_and(|meta| is_real_dir(&meta));
            self.validated_dirs.insert(rel.clone(), ok);
            if !ok {
                self.validated_dirs.insert(dir.to_path_buf(), false);
                return false;
            }
        }
        true
    }

    fn fallback(&self, file: &str) -> FastPathCheck {
        let Ok(path) = self.workspace.source_path(file) else {
            return FastPathCheck::Skip;
        };
        match path.metadata() {
            Ok(metadata) => FastPathCheck::File(path, metadata),
            Err(error) if error.kind() == ErrorKind::NotFound => FastPathCheck::Skip,
            Err(error) => FastPathCheck::Unreadable(error),
        }
    }

    fn validate(&mut self, file: &str) -> FastPathCheck {
        if file.is_empty() {
            return FastPathCheck::Skip;
        }
        let relative = Path::new(file);
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return FastPathCheck::Skip;
        }
        if !self.root_canonical {
            return self.fallback(file);
        }
        let parent = relative.parent().unwrap_or(Path::new(""));
        if !self.validate_dir(parent) {
            return FastPathCheck::Skip;
        }
        let full = self.workspace.root.join(relative);
        match fs::symlink_metadata(&full) {
            Ok(meta) if is_real_file(&meta) => FastPathCheck::File(full, meta),
            Ok(_) => FastPathCheck::Skip,
            Err(error) if error.kind() == ErrorKind::NotFound => FastPathCheck::Skip,
            Err(_) => self.fallback(file),
        }
    }
}

/// Validates workspace files against Section 1 of `.justless/index.bin` and, if
/// every file is unchanged, decodes the pre-assembled graph directly without
/// decoding raw AST references or re-running the resolver.
fn try_fast_open(
    workspace: &Workspace,
    candidates: &BTreeSet<String>,
    max_bytes: u64,
    initial_skipped: &BTreeMap<String, String>,
    sections: binary::Sections<'_>,
) -> Option<Index> {
    let (metas, skipped_binaries, graph_bytes) = binary::decode_file_metas(sections.fast).ok()?;
    let by_file: HashMap<&str, &binary::FileMeta> = metas
        .iter()
        .map(|meta| (meta.file.as_str(), meta))
        .collect();

    let mut skipped = initial_skipped.clone();
    let mut found_count = 0usize;
    let mut reused = 0usize;
    let mut validator = FastPathValidator::new(workspace);
    for file in candidates {
        let (path, metadata) = match validator.validate(file) {
            FastPathCheck::File(path, metadata) => (path, metadata),
            FastPathCheck::Skip => continue,
            FastPathCheck::Unreadable(error) => {
                skipped.insert(file.clone(), format!("unreadable: {error}"));
                continue;
            }
        };
        if metadata.len() > max_bytes {
            if !looks_binary(&path) && workspace.source_path(file).is_ok() {
                skipped.insert(
                    file.clone(),
                    format!(
                        "{} bytes, over max_file_bytes ({max_bytes})",
                        metadata.len()
                    ),
                );
            }
            continue;
        }
        let stamp = file_stamp(&metadata);
        if let Some(meta) = by_file.get(file.as_str()) {
            if stamp.is_some() && meta.stamp == stamp {
                reused += usize::from(meta.structured);
                found_count += 1;
                continue;
            }
            if stamp.is_none() && meta.stamp.is_none() {
                let bytes = fs::read(&path).ok()?;
                if std::str::from_utf8(&bytes).is_err() || bytes.contains(&0) {
                    return None;
                }
                if source_digest(&bytes) != meta.digest {
                    return None;
                }
                reused += usize::from(meta.structured);
                found_count += 1;
                continue;
            }
            return None;
        }
        // Previously skipped binary/non-UTF-8 file with an unchanged stamp: skip
        // immediately without reading the file body.
        if stamp.is_some() && skipped_binaries.get(file.as_str()).copied() == stamp {
            continue;
        }
        // Uncached or changed candidate: confirm exact workspace path (including
        // macOS ASCII case matching) before checking whether it is binary or source.
        let Ok(path) = workspace.source_path(file) else {
            continue;
        };
        // Candidate is not in the cached text-file table: only valid if it is a
        // binary or non-UTF-8 file that the index skips.
        match fs::read(&path) {
            Ok(bytes) if std::str::from_utf8(&bytes).is_err() || bytes.contains(&0) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                skipped.insert(file.clone(), format!("unreadable: {error}"));
                continue;
            }
            Ok(_) => return None,
        }
    }
    if found_count != metas.len() {
        return None;
    }

    let (definitions, edges, by_name, external_trait_impls) =
        binary::decode_graph(graph_bytes).ok()?;
    let mut index_by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (id, def) in definitions.iter().enumerate() {
        index_by_file
            .entry(def.location.file.clone())
            .or_default()
            .push(id);
    }
    let mut incoming = vec![Vec::new(); definitions.len()];
    let mut outgoing = vec![Vec::new(); definitions.len()];
    for (id, edge) in edges.iter().enumerate() {
        if edge.to >= incoming.len() {
            return None;
        }
        incoming[edge.to].push(id);
        if let Some(from) = edge.from {
            if from >= outgoing.len() {
                return None;
            }
            outgoing[from].push(id);
        }
    }

    let mut files = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut fingerprints = BTreeMap::new();
    let mut grammars = BTreeMap::new();
    let mut idl_languages = BTreeMap::new();
    for meta in metas {
        if let Some(error) = meta.error {
            errors.insert(meta.file.clone(), error);
        }
        if let Some(grammar) = meta.grammar {
            grammars.insert(meta.file.clone(), grammar);
        }
        if let Some(idl_lang) = meta.idl_language {
            idl_languages.insert(meta.file.clone(), idl_lang);
        }
        fingerprints.insert(meta.file.clone(), meta.fingerprint);
        files.insert(meta.file, meta.digest);
    }

    Some(Index {
        definitions,
        edges,
        errors,
        refresh: Refresh {
            parsed: 0,
            reused,
            removed: 0,
            skipped,
        },
        files,
        fingerprints,
        justless: "justless".into(),
        by_file: index_by_file,
        by_name,
        incoming,
        outgoing,
        external_trait_impls,
        source: Some(Box::new(Source::Lazy {
            raw_bytes: sections.raw.to_vec(),
            grammars,
            idl_languages,
            loaded: OnceLock::new(),
        })),
    })
}

/// Reads a valid raw parsed-file `Cache` from the primary checkout's
/// `.justless/index.bin` when running in a linked worktree without a local
/// cache yet. Fails open (`None`) on any missing, symlinked, incompatible, or
/// corrupt shared cache, and never mutates the shared directory.
fn read_worktree_seed_cache(workspace: &Workspace) -> Option<Cache> {
    let shared_dir = workspace.shared_worktree_state_dir()?;
    let shared_bin = shared_dir.join("index.bin");
    if !fs::symlink_metadata(&shared_bin).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let bytes = fs::read(&shared_bin).ok()?;
    let sections = binary::split_sections(&bytes).ok()?;
    if sections.version != VERSION {
        return None;
    }
    let cache = binary::decode_raw_cache(sections.raw).ok()?;
    (cache.version == VERSION).then_some(cache)
}

/// Loads the raw parsed-file `Cache` from Section 2 of `.justless/index.bin`,
/// falling back to a legacy `.justless/index.json` when present. Returns
/// `(cache, migrated)` where `migrated` is true whenever `.justless/index.bin`
/// was not used and should be written on save.
fn load_raw_cache(bin_bytes: Option<&[u8]>, json_path: &Path) -> Result<(Cache, bool)> {
    if let Some(bytes) = bin_bytes
        && let Ok(sections) = binary::split_sections(bytes)
        && sections.version == VERSION
        && let Ok(cache) = binary::decode_raw_cache(sections.raw)
    {
        return Ok((cache, false));
    }
    let cache = match justless_core::text::read_regular(json_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == ErrorKind::NotFound => Cache::default(),
        Err(error) => return Err(error).context("open source index"),
    };
    Ok((cache, true))
}

fn save_cache(
    bin_path: &Path,
    json_path: &Path,
    cache: &Cache,
    manifests_raw: &BTreeMap<String, String>,
    index: &Index,
) -> Result<()> {
    let encoded = binary::encode(cache, manifests_raw, index);
    write_bytes(bin_path, &encoded)?;
    let stub = format!("{{\"cache\":\"index.bin\",\"version\":{VERSION}}}\n");
    write_bytes(json_path, stub.as_bytes())?;
    Ok(())
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().context("output directory")?)?;
    temporary.write_all(bytes)?;
    temporary.persist(path)?;
    Ok(())
}

/// Compact two-section string-interned binary codec for `.justless/index.bin`.
///
/// Section 1 holds the file-validation table and the pre-assembled graph so
/// warm `Index::open` calls skip decoding raw AST references and re-running the
/// resolver. Section 2 holds the full string-interned `Cache` and manifest
/// sources for incremental updates and lazy `with_removed` / `rust_paths_at`.
mod binary {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;

    use anyhow::{Result, bail, ensure};

    use super::{
        Cache, Definition, Edge, FileStamp, Fingerprint, Index, LoadedSource, Parsed,
        ProjectConfigs, is_rust,
    };
    use justless_core::workspace::Location;
    use justless_syntax::idl_graph::{self, IdlLanguage};
    use justless_syntax::polyglot::{self, Grammar};
    use justless_syntax::rust_syntax::{
        Field, GenericPassthrough, HttpMethod, Import, Kind, MAX_TRAIT_BOUNDS, MAX_WRAPPERS,
        ModuleFile, ReceiverChain, ReceiverExpr, ReceiverRoot, ReceiverStep, Reference,
        RouteHandler, RustRoute, Symbol, SymbolType, Syntax, TraitImpl, TraitSupertrait, TypeRef,
        Wrapper,
    };

    const MAGIC: &[u8; 4] = b"JLIX";
    const FORMAT_VERSION: u32 = 4;

    /// Minimum serialized bytes for one `FileMeta` entry (flags + 2 string lengths).
    const MIN_FILE_META_BYTES: usize = 3;
    /// Fixed byte size of an encoded `FileStamp` (7 × 8-byte little-endian fields).
    const STAMP_BYTES: usize = 56;
    /// Minimum serialized bytes for one skipped-binary entry (non-empty path + `FileStamp`).
    const MIN_SKIPPED_BINARY_ENTRY_BYTES: usize = 2 + STAMP_BYTES;

    const META_STRUCTURED: u8 = 1 << 0;
    const META_GRAMMAR: u8 = 1 << 1;
    const META_ERROR: u8 = 1 << 2;
    const META_STAMP: u8 = 1 << 3;
    const META_FINGERPRINT: u8 = 1 << 4;
    const META_IDL: u8 = 1 << 5;

    const DEF_TEST: u8 = 1 << 0;
    const DEF_SAME_FILE: u8 = 1 << 1;
    const DEF_END_DELTA: u8 = 1 << 2;
    const DEF_DECL_DELTA: u8 = 1 << 3;

    const EDGE_INFERRED: u8 = 1 << 3;
    const EDGE_SAME_FROM: u8 = 1 << 4;
    const EDGE_SAME_FILE: u8 = 1 << 5;
    const EDGE_DISTINCT_END: u8 = 1 << 6;

    const ENTRY_SYNTAX: u8 = 1 << 0;
    const ENTRY_ERROR: u8 = 1 << 1;
    const ENTRY_FOREIGN: u8 = 1 << 2;
    const ENTRY_STAMP: u8 = 1 << 3;
    const ENTRY_FINGERPRINT: u8 = 1 << 4;
    const ENTRY_HELM: u8 = 1 << 5;
    const ENTRY_IDL: u8 = 1 << 6;
    const ENTRY_CPP_NS: u8 = 1 << 7;

    const SYM_TEST: u8 = 1 << 0;
    const SYM_END_DELTA: u8 = 1 << 3;
    const SYM_DECL_DELTA: u8 = 1 << 4;

    const REF_INFERRED: u8 = 1 << 3;
    const REF_SAME_FROM: u8 = 1 << 4;
    const REF_SAME_MODULE: u8 = 1 << 5;

    pub(super) struct Sections<'a> {
        pub(super) version: u32,
        pub(super) fast: &'a [u8],
        pub(super) raw: &'a [u8],
    }

    pub(super) struct FileMeta {
        pub(super) file: String,
        pub(super) digest: String,
        pub(super) structured: bool,
        pub(super) grammar: Option<Grammar>,
        pub(super) idl_language: Option<IdlLanguage>,
        pub(super) error: Option<String>,
        pub(super) fingerprint: Fingerprint,
        pub(super) stamp: Option<FileStamp>,
    }

    pub(super) fn encode(
        cache: &Cache,
        manifests_raw: &BTreeMap<String, String>,
        index: &Index,
    ) -> Vec<u8> {
        let fast = encode_fast_section(cache, index);
        let raw = encode_raw_section(cache, manifests_raw);

        let mut payload = Vec::with_capacity(16 + fast.len() + raw.len());
        payload.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        payload.extend_from_slice(&cache.version.to_le_bytes());
        payload.extend_from_slice(&(fast.len() as u64).to_le_bytes());
        payload.extend_from_slice(&fast);
        payload.extend_from_slice(&raw);

        let sum = checksum(&payload);
        let mut out = Vec::with_capacity(MAGIC.len() + 8 + payload.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&sum.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    pub(super) fn split_sections(bytes: &[u8]) -> Result<Sections<'_>> {
        ensure!(bytes.len() >= 28, "index cache truncated");
        ensure!(&bytes[..4] == MAGIC, "invalid index cache magic");
        let expected_sum = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
        let payload = &bytes[12..];
        ensure!(
            checksum(payload) == expected_sum,
            "index cache checksum mismatch"
        );

        let format_version = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        ensure!(
            format_version == FORMAT_VERSION,
            "unsupported index cache format version {format_version}"
        );
        let version = u32::from_le_bytes(payload[4..8].try_into().unwrap());
        let fast_len = usize::try_from(u64::from_le_bytes(payload[8..16].try_into().unwrap()))?;
        let rest = &payload[16..];
        ensure!(fast_len <= rest.len(), "index cache section truncated");
        Ok(Sections {
            version,
            fast: &rest[..fast_len],
            raw: &rest[fast_len..],
        })
    }

    fn encode_fast_section(cache: &Cache, index: &Index) -> Vec<u8> {
        let mut out = Vec::with_capacity(cache.files.len() * 200 + index.edges.len() * 6);
        write_varint(&mut out, cache.files.len() as u64);
        for (file, parsed) in &cache.files {
            let has_fingerprint = parsed.fingerprint.0.iter().any(|&word| word != 0);
            let mut flags = 0u8;
            if is_rust(file) || parsed.structured() {
                flags |= META_STRUCTURED;
            }
            if parsed.foreign.is_some() {
                flags |= META_GRAMMAR;
            }
            if parsed.idl.is_some() {
                flags |= META_IDL;
            }
            if parsed.error.is_some() {
                flags |= META_ERROR;
            }
            if parsed.stamp.is_some() {
                flags |= META_STAMP;
            }
            if has_fingerprint {
                flags |= META_FINGERPRINT;
            }
            out.push(flags);
            write_raw_str(&mut out, file);
            write_raw_str(&mut out, &parsed.digest);
            if let Some(facts) = &parsed.foreign {
                out.push(encode_grammar(facts.grammar));
            }
            if let Some(facts) = &parsed.idl {
                out.push(encode_idl_language(facts.language));
            }
            if let Some(error) = &parsed.error {
                write_raw_str(&mut out, error);
            }
            if has_fingerprint {
                for word in parsed.fingerprint.0 {
                    out.extend_from_slice(&word.to_le_bytes());
                }
            }
            if let Some(stamp) = parsed.stamp {
                write_stamp(&mut out, stamp);
            }
        }

        write_varint(&mut out, cache.skipped_binaries.len() as u64);
        for (file, &stamp) in &cache.skipped_binaries {
            write_raw_str(&mut out, file);
            write_stamp(&mut out, stamp);
        }

        // Pre-assembled graph body with its own compact string table for paths & kinds.
        let mut interner = Interner::default();
        let mut graph = Vec::with_capacity(index.definitions.len() * 24 + index.edges.len() * 6);

        write_varint(&mut graph, index.definitions.len() as u64);
        let mut prev_qualified = "";
        let mut prev_file: Option<u32> = None;
        for def in &index.definitions {
            let file_id = interner.intern(&def.location.file);
            let kind_id = interner.intern(&def.kind);
            let same_file = prev_file == Some(file_id);
            let mut flags = 0u8;
            if def.test {
                flags |= DEF_TEST;
            }
            if same_file {
                flags |= DEF_SAME_FILE;
            }
            if def.location.end >= def.location.start {
                flags |= DEF_END_DELTA;
            }
            if def.declaration >= def.location.start {
                flags |= DEF_DECL_DELTA;
            }
            graph.push(flags);
            let prefix = common_prefix_len(prev_qualified, &def.qualified);
            write_varint(&mut graph, prefix as u64);
            write_raw_str(&mut graph, &def.qualified[prefix..]);
            prev_qualified = &def.qualified;
            write_varint(&mut graph, u64::from(kind_id));
            if !same_file {
                write_varint(&mut graph, u64::from(file_id));
                prev_file = Some(file_id);
            }
            write_varint(&mut graph, def.location.start as u64);
            let end_val = if def.location.end >= def.location.start {
                def.location.end - def.location.start
            } else {
                def.location.end
            };
            write_varint(&mut graph, end_val as u64);
            let decl_val = if def.declaration >= def.location.start {
                def.declaration - def.location.start
            } else {
                def.declaration
            };
            write_varint(&mut graph, decl_val as u64);
        }

        write_varint(&mut graph, index.edges.len() as u64);
        let mut prev_from: Option<usize> = None;
        let mut prev_edge_file: Option<u32> = None;
        let mut prev_line: u64 = 0;
        for edge in &index.edges {
            let file_id = interner.intern(&edge.location.file);
            let same_from = edge.from == prev_from;
            let same_file = prev_edge_file == Some(file_id);
            let distinct_end = edge.location.end != edge.location.start;
            let mut flags = encode_kind(edge.kind);
            if edge.inferred {
                flags |= EDGE_INFERRED;
            }
            if same_from {
                flags |= EDGE_SAME_FROM;
            }
            if same_file {
                flags |= EDGE_SAME_FILE;
            }
            if distinct_end {
                flags |= EDGE_DISTINCT_END;
            }
            graph.push(flags);
            write_varint(&mut graph, edge.to as u64);
            let line = edge.location.start as u64;
            write_zigzag(&mut graph, line.wrapping_sub(prev_line) as i64);
            prev_line = line;
            if !same_from {
                write_opt_usize(&mut graph, edge.from);
                prev_from = edge.from;
            }
            if !same_file {
                write_varint(&mut graph, u64::from(file_id));
                prev_edge_file = Some(file_id);
            }
            if distinct_end {
                write_varint(&mut graph, edge.location.end as u64);
            }
        }

        write_varint(&mut graph, index.by_name.len() as u64);
        for (name, ids) in &index.by_name {
            write_raw_str(&mut graph, name);
            write_varint(&mut graph, ids.len() as u64);
            let mut prev_id: u64 = 0;
            for &id in ids {
                let id_u64 = id as u64;
                write_zigzag(&mut graph, id_u64.wrapping_sub(prev_id) as i64);
                prev_id = id_u64;
            }
        }

        write_varint(&mut graph, index.external_trait_impls.len() as u64);
        let mut prev_method: u64 = 0;
        for (&method_id, &target_id) in &index.external_trait_impls {
            let m_u64 = method_id as u64;
            write_zigzag(&mut graph, m_u64.wrapping_sub(prev_method) as i64);
            prev_method = m_u64;
            write_varint(&mut graph, target_id as u64);
        }

        write_varint(&mut out, interner.strings.len() as u64);
        for value in &interner.strings {
            write_raw_str(&mut out, value);
        }
        out.extend_from_slice(&graph);
        out
    }

    pub(super) type DecodedFastHeader<'a> = (Vec<FileMeta>, HashMap<String, FileStamp>, &'a [u8]);

    pub(super) fn decode_file_metas(bytes: &[u8]) -> Result<DecodedFastHeader<'_>> {
        let mut reader = Reader::new(bytes);
        let count = reader.read_usize()?;
        ensure!(
            count <= reader.remaining() / MIN_FILE_META_BYTES,
            "file metadata count exceeds remaining bytes"
        );
        let mut metas = Vec::with_capacity(count);
        for _ in 0..count {
            let flags = reader.read_u8()?;
            let file = reader.read_raw_string()?;
            let digest = reader.read_raw_string()?;
            let grammar = if flags & META_GRAMMAR != 0 {
                Some(decode_grammar(reader.read_u8()?)?)
            } else {
                None
            };
            let idl_language = if flags & META_IDL != 0 {
                Some(decode_idl_language(reader.read_u8()?)?)
            } else {
                None
            };
            let error = if flags & META_ERROR != 0 {
                Some(reader.read_raw_string()?)
            } else {
                None
            };
            let mut words = [0u64; 16];
            if flags & META_FINGERPRINT != 0 {
                for word in &mut words {
                    *word = reader.read_u64()?;
                }
            }
            let stamp = if flags & META_STAMP != 0 {
                Some(read_stamp(&mut reader)?)
            } else {
                None
            };
            metas.push(FileMeta {
                file,
                digest,
                structured: flags & META_STRUCTURED != 0,
                grammar,
                idl_language,
                error,
                fingerprint: Fingerprint(words),
                stamp,
            });
        }
        let skipped_count = reader.read_usize()?;
        ensure!(
            skipped_count <= reader.remaining() / MIN_SKIPPED_BINARY_ENTRY_BYTES,
            "skipped binary count exceeds remaining bytes"
        );
        let mut skipped_binaries = HashMap::with_capacity(skipped_count);
        for _ in 0..skipped_count {
            let file = reader.read_raw_string()?;
            ensure!(!file.is_empty(), "empty skipped binary file path");
            let stamp = read_stamp(&mut reader)?;
            ensure!(
                skipped_binaries.insert(file, stamp).is_none(),
                "duplicate skipped binary entry in index cache"
            );
        }
        Ok((metas, skipped_binaries, &bytes[reader.pos..]))
    }

    type DecodedGraph = (
        Vec<Definition>,
        Vec<Edge>,
        BTreeMap<String, Vec<usize>>,
        BTreeMap<usize, usize>,
    );

    pub(super) fn decode_graph(bytes: &[u8]) -> Result<DecodedGraph> {
        let mut reader = Reader::new(bytes);
        let string_count = reader.read_usize()?;
        let mut strings = Vec::with_capacity(string_count.min(reader.remaining()));
        for _ in 0..string_count {
            strings.push(reader.read_raw_string()?);
        }

        let def_count = reader.read_usize()?;
        let mut definitions = Vec::with_capacity(def_count.min(reader.remaining()));
        let mut prev_qualified = String::new();
        let mut prev_file: Option<String> = None;
        for _ in 0..def_count {
            let flags = reader.read_u8()?;
            let prefix_len = reader.read_usize()?;
            ensure!(
                prefix_len <= prev_qualified.len() && prev_qualified.is_char_boundary(prefix_len),
                "invalid qualified prefix length"
            );
            let suffix_len = reader.read_usize()?;
            let suffix = std::str::from_utf8(reader.take(suffix_len)?)?;
            let mut qualified = String::with_capacity(prefix_len + suffix_len);
            qualified.push_str(&prev_qualified[..prefix_len]);
            qualified.push_str(suffix);
            prev_qualified = qualified.clone();

            let kind = reader.read_interned(&strings)?;
            let file = if flags & DEF_SAME_FILE != 0 {
                prev_file
                    .as_ref()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing previous definition file"))?
            } else {
                let value = reader.read_interned(&strings)?;
                prev_file = Some(value.clone());
                value
            };
            let start = reader.read_usize()?;
            let end_raw = reader.read_usize()?;
            let end = if flags & DEF_END_DELTA != 0 {
                start
                    .checked_add(end_raw)
                    .ok_or_else(|| anyhow::anyhow!("definition end overflow"))?
            } else {
                end_raw
            };
            let decl_raw = reader.read_usize()?;
            let declaration = if flags & DEF_DECL_DELTA != 0 {
                start
                    .checked_add(decl_raw)
                    .ok_or_else(|| anyhow::anyhow!("definition declaration overflow"))?
            } else {
                decl_raw
            };
            definitions.push(Definition {
                qualified,
                kind,
                location: Location { file, start, end },
                declaration,
                test: flags & DEF_TEST != 0,
            });
        }

        let edge_count = reader.read_usize()?;
        let mut edges = Vec::with_capacity(edge_count.min(reader.remaining()));
        let mut prev_from: Option<usize> = None;
        let mut prev_edge_file: Option<String> = None;
        let mut prev_line: u64 = 0;
        for _ in 0..edge_count {
            let flags = reader.read_u8()?;
            let kind = decode_kind(flags & 0x07)?;
            let inferred = flags & EDGE_INFERRED != 0;
            let to = reader.read_usize()?;
            let delta = reader.read_zigzag()?;
            let line_u64 = prev_line.wrapping_add(delta as u64);
            prev_line = line_u64;
            let start = usize::try_from(line_u64)?;
            let from = if flags & EDGE_SAME_FROM != 0 {
                prev_from
            } else {
                let value = reader.read_opt_usize()?;
                prev_from = value;
                value
            };
            let file = if flags & EDGE_SAME_FILE != 0 {
                prev_edge_file
                    .as_ref()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing previous edge file"))?
            } else {
                let value = reader.read_interned(&strings)?;
                prev_edge_file = Some(value.clone());
                value
            };
            let end = if flags & EDGE_DISTINCT_END != 0 {
                reader.read_usize()?
            } else {
                start
            };
            edges.push(Edge {
                from,
                to,
                kind,
                location: Location { file, start, end },
                inferred,
            });
        }

        let name_count = reader.read_usize()?;
        let mut by_name = BTreeMap::new();
        for _ in 0..name_count {
            let name = reader.read_raw_string()?;
            let id_count = reader.read_usize()?;
            let mut ids = Vec::with_capacity(id_count.min(reader.remaining()));
            let mut prev_id: u64 = 0;
            for _ in 0..id_count {
                let delta = reader.read_zigzag()?;
                let id_u64 = prev_id.wrapping_add(delta as u64);
                prev_id = id_u64;
                ids.push(usize::try_from(id_u64)?);
            }
            by_name.insert(name, ids);
        }

        let ext_trait_count = reader.read_usize()?;
        let mut external_trait_impls = BTreeMap::new();
        let mut prev_method: u64 = 0;
        for _ in 0..ext_trait_count {
            let delta = reader.read_zigzag()?;
            let method_u64 = prev_method.wrapping_add(delta as u64);
            prev_method = method_u64;
            let method_id = usize::try_from(method_u64)?;
            let target_id = reader.read_usize()?;
            ensure!(
                method_id < definitions.len() && target_id < definitions.len(),
                "invalid external trait impl mapping ({method_id} -> {target_id})"
            );
            external_trait_impls.insert(method_id, target_id);
        }

        ensure!(reader.remaining() == 0, "trailing bytes in index graph");
        Ok((definitions, edges, by_name, external_trait_impls))
    }

    pub(super) fn encode_raw_section(
        cache: &Cache,
        manifests_raw: &BTreeMap<String, String>,
    ) -> Vec<u8> {
        let mut interner = Interner::default();
        let mut body = Vec::with_capacity(cache.files.len() * 256);
        write_varint(&mut body, cache.files.len() as u64);
        for (file, parsed) in &cache.files {
            let file_id = interner.intern(file);
            write_varint(&mut body, u64::from(file_id));
            encode_parsed(&mut body, &mut interner, parsed);
        }
        write_varint(&mut body, manifests_raw.len() as u64);
        for (file, text) in manifests_raw {
            write_raw_str(&mut body, file);
            write_raw_str(&mut body, text);
        }
        write_varint(&mut body, cache.skipped_binaries.len() as u64);
        for (file, &stamp) in &cache.skipped_binaries {
            write_raw_str(&mut body, file);
            write_stamp(&mut body, stamp);
        }

        let mut out = Vec::with_capacity(4 + interner.table_bytes + body.len());
        out.extend_from_slice(&cache.version.to_le_bytes());
        write_varint(&mut out, interner.strings.len() as u64);
        for value in &interner.strings {
            write_varint(&mut out, value.len() as u64);
            out.extend_from_slice(value.as_bytes());
        }
        out.extend_from_slice(&body);
        out
    }

    pub(super) fn decode_raw_cache(bytes: &[u8]) -> Result<Cache> {
        let (cache, _, _) = decode_raw_inner(bytes, false)?;
        Ok(cache)
    }

    pub(super) fn decode_raw_section(bytes: &[u8]) -> Result<LoadedSource> {
        decode_raw_inner(bytes, true)
    }

    fn decode_raw_inner(bytes: &[u8], parse_manifests: bool) -> Result<LoadedSource> {
        let mut reader = Reader::new(bytes);
        let version = reader.read_u32()?;

        let string_count = reader.read_usize()?;
        let mut strings = Vec::with_capacity(string_count.min(reader.remaining()));
        for _ in 0..string_count {
            strings.push(reader.read_raw_string()?);
        }

        let file_count = reader.read_usize()?;
        let mut files = BTreeMap::new();
        for _ in 0..file_count {
            let file = reader.read_interned(&strings)?;
            let parsed = decode_parsed(&mut reader, &strings)?;
            files.insert(file, parsed);
        }

        let manifest_count = reader.read_usize()?;
        let mut manifests = BTreeMap::new();
        let mut configs = ProjectConfigs::default();
        for _ in 0..manifest_count {
            let file = reader.read_raw_string()?;
            let text = reader.read_raw_string()?;
            if parse_manifests {
                let is_cargo = Path::new(&file)
                    .file_name()
                    .is_some_and(|name| name == "Cargo.toml");
                if is_cargo {
                    if let Ok(document) = text.parse::<toml_edit::DocumentMut>() {
                        manifests.insert(file, document);
                    }
                } else {
                    configs.insert(&file, &text);
                }
            }
        }
        let skipped_count = reader.read_usize()?;
        ensure!(
            skipped_count <= reader.remaining() / MIN_SKIPPED_BINARY_ENTRY_BYTES,
            "skipped binary count exceeds remaining bytes"
        );
        let mut skipped_binaries = BTreeMap::new();
        for _ in 0..skipped_count {
            let file = reader.read_raw_string()?;
            ensure!(!file.is_empty(), "empty skipped binary file path");
            let stamp = read_stamp(&mut reader)?;
            ensure!(
                skipped_binaries.insert(file, stamp).is_none(),
                "duplicate skipped binary entry in index cache"
            );
        }
        ensure!(reader.remaining() == 0, "trailing bytes in index cache");
        Ok((
            Cache {
                version,
                files,
                skipped_binaries,
            },
            manifests,
            configs,
        ))
    }

    fn common_prefix_len(a: &str, b: &str) -> usize {
        let mut len = a
            .as_bytes()
            .iter()
            .zip(b.as_bytes())
            .take_while(|(x, y)| x == y)
            .count();
        while len > 0 && !a.is_char_boundary(len) {
            len -= 1;
        }
        len
    }

    fn write_stamp(out: &mut Vec<u8>, stamp: FileStamp) {
        out.extend_from_slice(&stamp.device.to_le_bytes());
        out.extend_from_slice(&stamp.inode.to_le_bytes());
        out.extend_from_slice(&stamp.bytes.to_le_bytes());
        out.extend_from_slice(&stamp.modified.0.to_le_bytes());
        out.extend_from_slice(&stamp.modified.1.to_le_bytes());
        out.extend_from_slice(&stamp.changed.0.to_le_bytes());
        out.extend_from_slice(&stamp.changed.1.to_le_bytes());
    }

    fn read_stamp(reader: &mut Reader<'_>) -> Result<FileStamp> {
        Ok(FileStamp {
            device: reader.read_u64()?,
            inode: reader.read_u64()?,
            bytes: reader.read_u64()?,
            modified: (reader.read_i64()?, reader.read_i64()?),
            changed: (reader.read_i64()?, reader.read_i64()?),
        })
    }

    #[derive(Default)]
    struct Interner<'a> {
        index: HashMap<&'a str, u32>,
        strings: Vec<&'a str>,
        table_bytes: usize,
    }

    impl<'a> Interner<'a> {
        fn intern(&mut self, value: &'a str) -> u32 {
            if let Some(&id) = self.index.get(value) {
                return id;
            }
            let id = self.strings.len() as u32;
            self.index.insert(value, id);
            self.strings.push(value);
            self.table_bytes += value.len() + 2;
            id
        }
    }

    fn encode_parsed<'a>(out: &mut Vec<u8>, interner: &mut Interner<'a>, parsed: &'a Parsed) {
        let has_syntax = !parsed.syntax.symbols.is_empty()
            || !parsed.syntax.references.is_empty()
            || !parsed.syntax.imports.is_empty()
            || !parsed.syntax.modules.is_empty()
            || !parsed.syntax.symbol_types.is_empty()
            || !parsed.syntax.fields.is_empty()
            || !parsed.syntax.receivers.is_empty()
            || !parsed.syntax.passthroughs.is_empty()
            || !parsed.syntax.routes.is_empty()
            || !parsed.syntax.trait_impls.is_empty()
            || !parsed.syntax.trait_supertraits.is_empty();
        let has_fingerprint = parsed.fingerprint.0.iter().any(|&word| word != 0);
        let mut flags = 0u8;
        if has_syntax {
            flags |= ENTRY_SYNTAX;
        }
        if parsed.error.is_some() {
            flags |= ENTRY_ERROR;
        }
        if parsed.foreign.is_some() {
            flags |= ENTRY_FOREIGN;
        }
        if parsed.stamp.is_some() {
            flags |= ENTRY_STAMP;
        }
        if has_fingerprint {
            flags |= ENTRY_FINGERPRINT;
        }
        if parsed.helm.is_some() {
            flags |= ENTRY_HELM;
        }
        if parsed.idl.is_some() {
            flags |= ENTRY_IDL;
        }
        if !parsed.cpp_namespaces.is_empty() {
            flags |= ENTRY_CPP_NS;
        }
        out.push(flags);
        write_raw_str(out, &parsed.digest);
        if let Some(error) = &parsed.error {
            write_raw_str(out, error);
        }
        if has_fingerprint {
            for word in parsed.fingerprint.0 {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        if let Some(stamp) = parsed.stamp {
            out.extend_from_slice(&stamp.device.to_le_bytes());
            out.extend_from_slice(&stamp.inode.to_le_bytes());
            out.extend_from_slice(&stamp.bytes.to_le_bytes());
            out.extend_from_slice(&stamp.modified.0.to_le_bytes());
            out.extend_from_slice(&stamp.modified.1.to_le_bytes());
            out.extend_from_slice(&stamp.changed.0.to_le_bytes());
            out.extend_from_slice(&stamp.changed.1.to_le_bytes());
        }
        if has_syntax {
            encode_syntax(out, interner, &parsed.syntax);
        }
        if let Some(facts) = &parsed.foreign {
            encode_foreign(out, interner, facts);
        }
        if let Some(facts) = &parsed.helm {
            encode_helm(out, interner, facts);
        }
        if let Some(facts) = &parsed.idl {
            encode_idl(out, interner, facts);
        }
        if !parsed.cpp_namespaces.is_empty() {
            write_varint(out, parsed.cpp_namespaces.len() as u64);
            for (&idx, ns) in &parsed.cpp_namespaces {
                write_varint(out, idx as u64);
                let ns_id = interner.intern(ns);
                write_varint(out, u64::from(ns_id));
            }
        }
    }

    fn decode_parsed(reader: &mut Reader<'_>, strings: &[String]) -> Result<Parsed> {
        let flags = reader.read_u8()?;
        let digest = reader.read_raw_string()?;
        let error = if flags & ENTRY_ERROR != 0 {
            Some(reader.read_raw_string()?)
        } else {
            None
        };
        let mut words = [0u64; 16];
        if flags & ENTRY_FINGERPRINT != 0 {
            for word in &mut words {
                *word = reader.read_u64()?;
            }
        }
        let stamp = if flags & ENTRY_STAMP != 0 {
            Some(FileStamp {
                device: reader.read_u64()?,
                inode: reader.read_u64()?,
                bytes: reader.read_u64()?,
                modified: (reader.read_i64()?, reader.read_i64()?),
                changed: (reader.read_i64()?, reader.read_i64()?),
            })
        } else {
            None
        };
        let syntax = if flags & ENTRY_SYNTAX != 0 {
            decode_syntax(reader, strings)?
        } else {
            Syntax::default()
        };
        let foreign = if flags & ENTRY_FOREIGN != 0 {
            Some(decode_foreign(reader, strings)?)
        } else {
            None
        };
        let helm = if flags & ENTRY_HELM != 0 {
            Some(decode_helm(reader, strings)?)
        } else {
            None
        };
        let idl = if flags & ENTRY_IDL != 0 {
            Some(decode_idl(reader, strings)?)
        } else {
            None
        };
        let cpp_namespaces = if flags & ENTRY_CPP_NS != 0 {
            let count = reader.read_usize()?;
            let max_defs = foreign.as_ref().map_or(0, |f| f.definitions.len());
            ensure!(count <= max_defs, "cpp namespace count exceeds definitions");
            let mut map = BTreeMap::new();
            for _ in 0..count {
                let idx = reader.read_usize()?;
                ensure!(idx < max_defs, "cpp namespace index out of bounds");
                let ns = reader.read_interned(strings)?;
                map.insert(idx, ns);
            }
            map
        } else {
            BTreeMap::new()
        };
        Ok(Parsed {
            digest,
            syntax,
            error,
            foreign,
            helm,
            idl,
            cpp_namespaces,
            fingerprint: Fingerprint(words),
            stamp,
        })
    }

    fn encode_syntax<'a>(out: &mut Vec<u8>, interner: &mut Interner<'a>, syntax: &'a Syntax) {
        write_varint(out, syntax.symbols.len() as u64);
        for symbol in &syntax.symbols {
            let path_tag = symbol.path.len().min(3) as u8;
            let mut flags = path_tag << 1;
            if symbol.test {
                flags |= SYM_TEST;
            }
            if symbol.end >= symbol.start {
                flags |= SYM_END_DELTA;
            }
            if symbol.declaration >= symbol.start {
                flags |= SYM_DECL_DELTA;
            }
            out.push(flags);
            write_varint(out, u64::from(interner.intern(&symbol.name)));
            write_varint(out, u64::from(interner.intern(&symbol.kind)));
            if path_tag == 3 {
                write_varint(out, symbol.path.len() as u64);
            }
            for segment in &symbol.path {
                write_varint(out, u64::from(interner.intern(segment)));
            }
            write_varint(out, symbol.start as u64);
            let end_val = if symbol.end >= symbol.start {
                symbol.end - symbol.start
            } else {
                symbol.end
            };
            write_varint(out, end_val as u64);
            let decl_val = if symbol.declaration >= symbol.start {
                symbol.declaration - symbol.start
            } else {
                symbol.declaration
            };
            write_varint(out, decl_val as u64);
        }

        write_varint(out, syntax.references.len() as u64);
        let mut prev_from: Option<usize> = None;
        let mut prev_module: &[String] = &[];
        let mut prev_line: u64 = 0;
        for reference in &syntax.references {
            let path_tag = reference.path.len().min(3) as u8;
            let mut flags = encode_kind(reference.kind) | (path_tag << 6);
            if reference.inferred_receiver {
                flags |= REF_INFERRED;
            }
            let same_from = reference.from == prev_from;
            if same_from {
                flags |= REF_SAME_FROM;
            }
            let same_module = reference.module.as_slice() == prev_module;
            if same_module {
                flags |= REF_SAME_MODULE;
            }
            out.push(flags);
            let line = reference.line as u64;
            write_zigzag(out, line.wrapping_sub(prev_line) as i64);
            prev_line = line;
            if !same_from {
                write_opt_usize(out, reference.from);
                prev_from = reference.from;
            }
            if !same_module {
                write_varint(out, reference.module.len() as u64);
                for segment in &reference.module {
                    write_varint(out, u64::from(interner.intern(segment)));
                }
                prev_module = &reference.module;
            }
            if path_tag == 3 {
                write_varint(out, reference.path.len() as u64);
            }
            for segment in &reference.path {
                write_varint(out, u64::from(interner.intern(segment)));
            }
        }

        write_varint(out, syntax.imports.len() as u64);
        for import in &syntax.imports {
            write_opt_usize(out, import.from);
            write_opt_interned(out, interner, import.alias.as_deref());
            write_interned_slice(out, interner, &import.module);
            write_interned_slice(out, interner, &import.path);
        }

        write_varint(out, syntax.modules.len() as u64);
        for module in &syntax.modules {
            write_opt_interned(out, interner, module.override_path.as_deref());
            write_interned_slice(out, interner, &module.path);
        }

        write_varint(out, syntax.symbol_types.len() as u64);
        for entry in &syntax.symbol_types {
            write_varint(out, entry.symbol as u64);
            write_varint(out, entry.module_len as u64);
            encode_type_ref(out, interner, &entry.ty);
        }

        write_varint(out, syntax.fields.len() as u64);
        for field in &syntax.fields {
            write_varint(out, field.owner as u64);
            write_varint(out, u64::from(interner.intern(&field.name)));
            encode_type_ref(out, interner, &field.ty);
        }

        write_varint(out, syntax.receivers.len() as u64);
        for chain in &syntax.receivers {
            write_varint(out, chain.reference as u64);
            encode_receiver_root(out, interner, &chain.root);
            encode_receiver_steps(out, interner, &chain.steps);
        }

        write_varint(out, syntax.passthroughs.len() as u64);
        for pt in &syntax.passthroughs {
            write_varint(out, pt.symbol as u64);
            out.push(u8::from(pt.is_async));
            encode_wrappers(out, &pt.param_wrappers);
            encode_wrappers(out, &pt.return_wrappers);
        }

        write_varint(out, syntax.routes.len() as u64);
        for route in &syntax.routes {
            out.push(encode_opt_http_method(route.method));
            write_varint(out, u64::from(interner.intern(&route.path)));
            match &route.handler {
                RouteHandler::Symbol(id) => {
                    out.push(0);
                    write_varint(out, *id as u64);
                }
                RouteHandler::Path { module, from, path } => {
                    out.push(1);
                    write_opt_usize(out, *from);
                    write_interned_slice(out, interner, module);
                    write_interned_slice(out, interner, path);
                }
            }
        }

        write_varint(out, syntax.trait_impls.len() as u64);
        for ti in &syntax.trait_impls {
            write_opt_usize(out, ti.from);
            write_interned_slice(out, interner, &ti.module);
            write_interned_slice(out, interner, &ti.trait_path);
            write_interned_slice(out, interner, &ti.target_path);
            write_varint(out, ti.methods.len() as u64);
            for &method in &ti.methods {
                write_varint(out, method as u64);
            }
        }

        write_varint(out, syntax.trait_supertraits.len() as u64);
        for st in &syntax.trait_supertraits {
            write_varint(out, st.trait_symbol as u64);
            write_interned_slice(out, interner, &st.supertrait_path);
        }
    }

    fn encode_wrapper(w: Wrapper) -> u8 {
        match w {
            Wrapper::Fallible => 0,
            Wrapper::Box => 1,
            Wrapper::Arc => 2,
            Wrapper::Rc => 3,
            Wrapper::Pin => 4,
            Wrapper::Cow => 5,
            Wrapper::ManuallyDrop => 6,
            Wrapper::Guard => 7,
            Wrapper::Mutex => 8,
            Wrapper::DirectMutex => 9,
            Wrapper::AsyncMutex => 10,
            Wrapper::RwLock => 11,
            Wrapper::DirectRwLock => 12,
            Wrapper::AsyncRwLock => 13,
            Wrapper::LockPending => 14,
            Wrapper::PoisonError => 15,
            Wrapper::RefCell => 16,
            Wrapper::Cell => 17,
            Wrapper::OnceCell => 18,
            Wrapper::Collection => 19,
            Wrapper::Set => 20,
            Wrapper::Map => 21,
            Wrapper::MapEntry => 22,
            Wrapper::Iter => 23,
            Wrapper::MapIter => 24,
            Wrapper::EnumerateIter => 25,
            Wrapper::MapPair => 26,
        }
    }

    fn decode_wrapper(tag: u8) -> Result<Wrapper> {
        Ok(match tag {
            0 => Wrapper::Fallible,
            1 => Wrapper::Box,
            2 => Wrapper::Arc,
            3 => Wrapper::Rc,
            4 => Wrapper::Pin,
            5 => Wrapper::Cow,
            6 => Wrapper::ManuallyDrop,
            7 => Wrapper::Guard,
            8 => Wrapper::Mutex,
            9 => Wrapper::DirectMutex,
            10 => Wrapper::AsyncMutex,
            11 => Wrapper::RwLock,
            12 => Wrapper::DirectRwLock,
            13 => Wrapper::AsyncRwLock,
            14 => Wrapper::LockPending,
            15 => Wrapper::PoisonError,
            16 => Wrapper::RefCell,
            17 => Wrapper::Cell,
            18 => Wrapper::OnceCell,
            19 => Wrapper::Collection,
            20 => Wrapper::Set,
            21 => Wrapper::Map,
            22 => Wrapper::MapEntry,
            23 => Wrapper::Iter,
            24 => Wrapper::MapIter,
            25 => Wrapper::EnumerateIter,
            26 => Wrapper::MapPair,
            other => bail!("invalid wrapper tag {other}"),
        })
    }

    fn encode_wrappers(out: &mut Vec<u8>, wrappers: &[Wrapper]) {
        out.push(wrappers.len().min(MAX_WRAPPERS) as u8);
        for &w in wrappers.iter().take(MAX_WRAPPERS) {
            out.push(encode_wrapper(w));
        }
    }

    fn decode_wrappers(reader: &mut Reader<'_>) -> Result<Vec<Wrapper>> {
        let len = usize::from(reader.read_u8()?);
        ensure!(len <= MAX_WRAPPERS, "wrapper stack exceeds limit {len}");
        let mut wrappers = Vec::with_capacity(len);
        for _ in 0..len {
            wrappers.push(decode_wrapper(reader.read_u8()?)?);
        }
        Ok(wrappers)
    }

    fn encode_type_ref<'a>(out: &mut Vec<u8>, interner: &mut Interner<'a>, ty: &'a TypeRef) {
        let flags = (u8::from(ty.is_async) << 7)
            | (u8::from(ty.key.is_some()) << 6)
            | (u8::from(ty.err.is_some()) << 5)
            | (u8::from(!ty.bounds.is_empty()) << 4);
        out.push(flags);
        encode_wrappers(out, &ty.wrappers);
        write_interned_slice(out, interner, &ty.path);
        if let Some(key) = &ty.key {
            encode_type_ref(out, interner, key);
        }
        if let Some(err) = &ty.err {
            encode_type_ref(out, interner, err);
        }
        if !ty.bounds.is_empty() {
            let count = ty.bounds.len().min(MAX_TRAIT_BOUNDS);
            out.push(count as u8);
            for bound in ty.bounds.iter().take(count) {
                write_interned_slice(out, interner, bound);
            }
        }
    }

    fn decode_type_ref(reader: &mut Reader<'_>, strings: &[String], depth: u8) -> Result<TypeRef> {
        ensure!(depth < 4, "nested type ref exceeds depth limit");
        let flags = reader.read_u8()?;
        let is_async = flags & 0x80 != 0;
        let has_key = flags & 0x40 != 0;
        let has_err = flags & 0x20 != 0;
        let has_bounds = flags & 0x10 != 0;
        let wrappers = decode_wrappers(reader)?;
        let path = reader.read_interned_slice(strings)?;
        let key = if has_key {
            Some(Box::new(decode_type_ref(reader, strings, depth + 1)?))
        } else {
            None
        };
        let err = if has_err {
            Some(Box::new(decode_type_ref(reader, strings, depth + 1)?))
        } else {
            None
        };
        let bounds = if has_bounds {
            let count = usize::from(reader.read_u8()?);
            ensure!(
                count <= MAX_TRAIT_BOUNDS,
                "trait bound count exceeds limit {count}"
            );
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                out.push(reader.read_interned_slice(strings)?);
            }
            out
        } else {
            Vec::new()
        };
        Ok(TypeRef {
            path,
            wrappers,
            key,
            err,
            bounds,
            is_async,
        })
    }

    fn encode_receiver_root<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        root: &'a ReceiverRoot,
    ) {
        match root {
            ReceiverRoot::Type(ty) => {
                out.push(0);
                encode_type_ref(out, interner, ty);
            }
            ReceiverRoot::Call(path) => {
                out.push(1);
                write_interned_slice(out, interner, path);
            }
            ReceiverRoot::Value(path) => {
                out.push(2);
                write_interned_slice(out, interner, path);
            }
            ReceiverRoot::CallWithArg { path, arg } => {
                out.push(3);
                write_interned_slice(out, interner, path);
                encode_receiver_root(out, interner, &arg.root);
                encode_receiver_steps(out, interner, &arg.steps);
            }
        }
    }

    fn encode_receiver_steps<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        steps: &'a [ReceiverStep],
    ) {
        write_varint(out, steps.len() as u64);
        for step in steps {
            match step {
                ReceiverStep::Unwrap => out.push(0),
                ReceiverStep::Await => out.push(1),
                ReceiverStep::Field(name) => {
                    out.push(2);
                    write_varint(out, u64::from(interner.intern(name)));
                }
                ReceiverStep::Method(name) => {
                    out.push(3);
                    write_varint(out, u64::from(interner.intern(name)));
                }
                ReceiverStep::UnwrapErr => out.push(4),
                ReceiverStep::Deref => out.push(5),
                ReceiverStep::Index => out.push(6),
                ReceiverStep::IterElem => out.push(7),
                ReceiverStep::ClosureItem => out.push(8),
                ReceiverStep::TupleField(idx) => {
                    out.push(9);
                    out.push(*idx);
                }
                ReceiverStep::Wrap(w) => {
                    out.push(10);
                    out.push(encode_wrapper(*w));
                }
            }
        }
    }

    fn decode_receiver_root(
        reader: &mut Reader<'_>,
        strings: &[String],
        depth: u8,
    ) -> Result<ReceiverRoot> {
        ensure!(depth < 6, "nested receiver root exceeds depth limit");
        match reader.read_u8()? {
            0 => Ok(ReceiverRoot::Type(decode_type_ref(reader, strings, 0)?)),
            1 => Ok(ReceiverRoot::Call(reader.read_interned_slice(strings)?)),
            2 => Ok(ReceiverRoot::Value(reader.read_interned_slice(strings)?)),
            3 => {
                let path = reader.read_interned_slice(strings)?;
                let arg_root = decode_receiver_root(reader, strings, depth + 1)?;
                let arg_steps = decode_receiver_steps(reader, strings)?;
                Ok(ReceiverRoot::CallWithArg {
                    path,
                    arg: Box::new(ReceiverExpr {
                        root: arg_root,
                        steps: arg_steps,
                    }),
                })
            }
            other => bail!("invalid receiver root tag {other}"),
        }
    }

    fn decode_receiver_steps(
        reader: &mut Reader<'_>,
        strings: &[String],
    ) -> Result<Vec<ReceiverStep>> {
        let step_count = reader.read_usize()?;
        let mut steps = Vec::with_capacity(step_count.min(reader.remaining()));
        for _ in 0..step_count {
            let step = match reader.read_u8()? {
                0 => ReceiverStep::Unwrap,
                1 => ReceiverStep::Await,
                2 => ReceiverStep::Field(reader.read_interned(strings)?),
                3 => ReceiverStep::Method(reader.read_interned(strings)?),
                4 => ReceiverStep::UnwrapErr,
                5 => ReceiverStep::Deref,
                6 => ReceiverStep::Index,
                7 => ReceiverStep::IterElem,
                8 => ReceiverStep::ClosureItem,
                9 => ReceiverStep::TupleField(reader.read_u8()?),
                10 => ReceiverStep::Wrap(decode_wrapper(reader.read_u8()?)?),
                other => bail!("invalid receiver step tag {other}"),
            };
            steps.push(step);
        }
        Ok(steps)
    }

    fn decode_syntax(reader: &mut Reader<'_>, strings: &[String]) -> Result<Syntax> {
        let sym_count = reader.read_usize()?;
        let mut symbols = Vec::with_capacity(sym_count.min(reader.remaining()));
        for _ in 0..sym_count {
            let flags = reader.read_u8()?;
            let name = reader.read_interned(strings)?;
            let kind = reader.read_interned(strings)?;
            let path_tag = (flags >> 1) & 0x03;
            let path_len = if path_tag == 3 {
                reader.read_usize()?
            } else {
                usize::from(path_tag)
            };
            let path = reader.read_interned_vec(strings, path_len)?;
            let start = reader.read_usize()?;
            let end_raw = reader.read_usize()?;
            let end = if flags & SYM_END_DELTA != 0 {
                start
                    .checked_add(end_raw)
                    .ok_or_else(|| anyhow::anyhow!("symbol end overflow"))?
            } else {
                end_raw
            };
            let decl_raw = reader.read_usize()?;
            let declaration = if flags & SYM_DECL_DELTA != 0 {
                start
                    .checked_add(decl_raw)
                    .ok_or_else(|| anyhow::anyhow!("symbol declaration overflow"))?
            } else {
                decl_raw
            };
            symbols.push(Symbol {
                bytes: 0..0,
                name,
                path,
                kind,
                start,
                end,
                declaration,
                test: flags & SYM_TEST != 0,
            });
        }

        let ref_count = reader.read_usize()?;
        let mut references = Vec::with_capacity(ref_count.min(reader.remaining()));
        let mut prev_from: Option<usize> = None;
        let mut prev_module: Vec<String> = Vec::new();
        let mut prev_line: u64 = 0;
        for _ in 0..ref_count {
            let flags = reader.read_u8()?;
            let kind = decode_kind(flags & 0x07)?;
            let inferred_receiver = flags & REF_INFERRED != 0;
            let delta = reader.read_zigzag()?;
            let line_u64 = prev_line.wrapping_add(delta as u64);
            prev_line = line_u64;
            let line = usize::try_from(line_u64)?;
            let from = if flags & REF_SAME_FROM != 0 {
                prev_from
            } else {
                let value = reader.read_opt_usize()?;
                prev_from = value;
                value
            };
            let module = if flags & REF_SAME_MODULE != 0 {
                prev_module.clone()
            } else {
                let len = reader.read_usize()?;
                let value = reader.read_interned_vec(strings, len)?;
                prev_module = value.clone();
                value
            };
            let path_tag = flags >> 6;
            let path_len = if path_tag == 3 {
                reader.read_usize()?
            } else {
                usize::from(path_tag)
            };
            let path = reader.read_interned_vec(strings, path_len)?;
            references.push(Reference {
                path,
                module,
                from,
                kind,
                line,
                inferred_receiver,
            });
        }

        let import_count = reader.read_usize()?;
        let mut imports = Vec::with_capacity(import_count.min(reader.remaining()));
        for _ in 0..import_count {
            let from = reader.read_opt_usize()?;
            let alias = reader.read_opt_interned(strings)?;
            let module = reader.read_interned_slice(strings)?;
            let path = reader.read_interned_slice(strings)?;
            imports.push(Import {
                module,
                from,
                alias,
                path,
            });
        }

        let mod_count = reader.read_usize()?;
        let mut modules = Vec::with_capacity(mod_count.min(reader.remaining()));
        for _ in 0..mod_count {
            let override_path = reader.read_opt_interned(strings)?;
            let path = reader.read_interned_slice(strings)?;
            modules.push(ModuleFile {
                path,
                override_path,
            });
        }

        let type_count = reader.read_usize()?;
        let mut symbol_types = Vec::with_capacity(type_count.min(reader.remaining() / 3));
        for _ in 0..type_count {
            let symbol = reader.read_usize()?;
            ensure!(symbol < symbols.len(), "invalid symbol type owner {symbol}");
            let module_len = reader.read_usize()?;
            ensure!(
                module_len <= symbols[symbol].path.len(),
                "invalid symbol type module length {module_len}"
            );
            let ty = decode_type_ref(reader, strings, 0)?;
            symbol_types.push(SymbolType {
                symbol,
                module_len,
                ty,
            });
        }

        let field_count = reader.read_usize()?;
        let mut fields = Vec::with_capacity(field_count.min(reader.remaining() / 3));
        for _ in 0..field_count {
            let owner = reader.read_usize()?;
            ensure!(owner < symbols.len(), "invalid field owner {owner}");
            let name = reader.read_interned(strings)?;
            let ty = decode_type_ref(reader, strings, 0)?;
            fields.push(Field { owner, name, ty });
        }

        let receiver_count = reader.read_usize()?;
        let mut receivers = Vec::with_capacity(receiver_count.min(reader.remaining() / 3));
        for _ in 0..receiver_count {
            let reference = reader.read_usize()?;
            ensure!(
                reference < references.len(),
                "invalid receiver chain reference {reference}"
            );
            let root = decode_receiver_root(reader, strings, 0)?;
            let steps = decode_receiver_steps(reader, strings)?;
            receivers.push(ReceiverChain {
                reference,
                root,
                steps,
            });
        }

        let passthrough_count = reader.read_usize()?;
        let mut passthroughs = Vec::with_capacity(passthrough_count.min(reader.remaining() / 4));
        for _ in 0..passthrough_count {
            let symbol = reader.read_usize()?;
            ensure!(
                symbol < symbols.len(),
                "invalid generic passthrough symbol {symbol}"
            );
            let is_async = match reader.read_u8()? {
                0 => false,
                1 => true,
                other => bail!("invalid bool byte {other}"),
            };
            let param_wrappers = decode_wrappers(reader)?;
            let return_wrappers = decode_wrappers(reader)?;
            passthroughs.push(GenericPassthrough {
                symbol,
                param_wrappers,
                return_wrappers,
                is_async,
            });
        }

        let route_count = reader.read_usize()?;
        let mut routes = Vec::with_capacity(route_count.min(reader.remaining() / 3));
        for _ in 0..route_count {
            let method = decode_opt_http_method(reader.read_u8()?)?;
            let path = reader.read_interned(strings)?;
            let handler = match reader.read_u8()? {
                0 => {
                    let id = reader.read_usize()?;
                    ensure!(id < symbols.len(), "invalid rust route handler {id}");
                    RouteHandler::Symbol(id)
                }
                1 => {
                    let from = reader.read_opt_usize()?;
                    if let Some(id) = from {
                        ensure!(id < symbols.len(), "invalid rust route owner {id}");
                    }
                    let module = reader.read_interned_slice(strings)?;
                    let path = reader.read_interned_slice(strings)?;
                    RouteHandler::Path { module, from, path }
                }
                other => bail!("invalid rust route handler tag {other}"),
            };
            routes.push(RustRoute {
                method,
                path,
                handler,
            });
        }

        let trait_impl_count = reader.read_usize()?;
        let mut trait_impls = Vec::with_capacity(trait_impl_count.min(reader.remaining() / 5));
        for _ in 0..trait_impl_count {
            let from = reader.read_opt_usize()?;
            if let Some(id) = from {
                ensure!(id < symbols.len(), "invalid trait impl owner {id}");
            }
            let module = reader.read_interned_slice(strings)?;
            let trait_path = reader.read_interned_slice(strings)?;
            let target_path = reader.read_interned_slice(strings)?;
            let method_count = reader.read_usize()?;
            let mut methods = Vec::with_capacity(method_count.min(reader.remaining()));
            for _ in 0..method_count {
                let id = reader.read_usize()?;
                ensure!(id < symbols.len(), "invalid trait impl method {id}");
                methods.push(id);
            }
            trait_impls.push(TraitImpl {
                module,
                from,
                trait_path,
                target_path,
                methods,
            });
        }

        let supertrait_count = reader.read_usize()?;
        let mut trait_supertraits =
            Vec::with_capacity(supertrait_count.min(reader.remaining() / 2));
        for _ in 0..supertrait_count {
            let trait_symbol = reader.read_usize()?;
            ensure!(
                trait_symbol < symbols.len(),
                "invalid trait supertrait symbol {trait_symbol}"
            );
            let supertrait_path = reader.read_interned_slice(strings)?;
            trait_supertraits.push(TraitSupertrait {
                trait_symbol,
                supertrait_path,
            });
        }

        Ok(Syntax {
            use_ranges: Vec::new(),
            symbols,
            references,
            imports,
            modules,
            symbol_types,
            fields,
            receivers,
            passthroughs,
            routes,
            trait_impls,
            trait_supertraits,
        })
    }

    fn encode_polyglot_defs<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        definitions: &'a [polyglot::Definition],
    ) {
        write_varint(out, definitions.len() as u64);
        for def in definitions {
            write_varint(out, u64::from(interner.intern(&def.name)));
            write_varint(out, u64::from(interner.intern(&def.kind)));
            write_varint(out, u64::from(interner.intern(&def.path)));
            write_varint(out, def.start as u64);
            write_varint(out, def.end as u64);
            write_varint(out, def.declaration as u64);
            out.push(u8::from(def.test));
        }
    }

    fn decode_polyglot_defs(
        reader: &mut Reader<'_>,
        strings: &[String],
    ) -> Result<Vec<polyglot::Definition>> {
        let def_count = reader.read_usize()?;
        let mut definitions = Vec::with_capacity(def_count.min(reader.remaining() / 7));
        for _ in 0..def_count {
            let name = reader.read_interned(strings)?;
            let kind = reader.read_interned(strings)?;
            let path = reader.read_interned(strings)?;
            let start = reader.read_usize()?;
            let end = reader.read_usize()?;
            let declaration = reader.read_usize()?;
            let test = match reader.read_u8()? {
                0 => false,
                1 => true,
                other => bail!("invalid bool byte {other}"),
            };
            definitions.push(polyglot::Definition {
                bytes: 0..0,
                signature_start: 0,
                header_end: 0,
                name,
                kind,
                path,
                start,
                end,
                declaration,
                test,
            });
        }
        Ok(definitions)
    }

    fn encode_polyglot_refs<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        references: &'a [polyglot::Reference],
        with_qual_target: bool,
    ) {
        write_varint(out, references.len() as u64);
        let mut prev_line: u64 = 0;
        for reference in references {
            out.push(encode_kind(reference.kind));
            write_varint(out, u64::from(interner.intern(&reference.name)));
            write_opt_usize(out, reference.from);
            let line = reference.line as u64;
            write_zigzag(out, line.wrapping_sub(prev_line) as i64);
            prev_line = line;
            if with_qual_target {
                write_opt_interned(out, interner, reference.qualifier.as_deref());
                write_opt_usize(out, reference.target);
            }
        }
    }

    fn decode_polyglot_refs(
        reader: &mut Reader<'_>,
        strings: &[String],
        def_count: usize,
        with_qual_target: bool,
        label: &str,
    ) -> Result<Vec<polyglot::Reference>> {
        let ref_count = reader.read_usize()?;
        let mut references = Vec::with_capacity(ref_count.min(reader.remaining() / 4));
        let mut prev_line: u64 = 0;
        for _ in 0..ref_count {
            let kind = decode_kind(reader.read_u8()?)?;
            let name = reader.read_interned(strings)?;
            let from = reader.read_opt_usize()?;
            if let Some(id) = from {
                ensure!(id < def_count, "invalid {label} reference owner {id}");
            }
            let delta = reader.read_zigzag()?;
            let line_u64 = prev_line.wrapping_add(delta as u64);
            prev_line = line_u64;
            let line = usize::try_from(line_u64)?;
            let (qualifier, target) = if with_qual_target {
                let qualifier = reader.read_opt_interned(strings)?;
                let target = reader.read_opt_usize()?;
                if let Some(id) = target {
                    ensure!(id < def_count, "invalid {label} reference target {id}");
                }
                (qualifier, target)
            } else {
                (None, None)
            };
            references.push(polyglot::Reference {
                qualifier,
                target,
                name,
                from,
                line,
                kind,
            });
        }
        Ok(references)
    }

    const IMPORT_REEXPORT: u8 = 1 << 0;
    const IMPORT_WILDCARD: u8 = 1 << 1;
    const IMPORT_NAMESPACE: u8 = 1 << 2;

    fn encode_opt_http_method(method: Option<HttpMethod>) -> u8 {
        match method {
            None => 0,
            Some(HttpMethod::Get) => 1,
            Some(HttpMethod::Post) => 2,
            Some(HttpMethod::Put) => 3,
            Some(HttpMethod::Patch) => 4,
            Some(HttpMethod::Delete) => 5,
            Some(HttpMethod::Head) => 6,
            Some(HttpMethod::Options) => 7,
        }
    }

    fn decode_opt_http_method(tag: u8) -> Result<Option<HttpMethod>> {
        Ok(match tag {
            0 => None,
            1 => Some(HttpMethod::Get),
            2 => Some(HttpMethod::Post),
            3 => Some(HttpMethod::Put),
            4 => Some(HttpMethod::Patch),
            5 => Some(HttpMethod::Delete),
            6 => Some(HttpMethod::Head),
            7 => Some(HttpMethod::Options),
            other => bail!("invalid http method tag {other}"),
        })
    }

    fn encode_polyglot_imports<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        imports: &'a [polyglot::Import],
    ) {
        write_varint(out, imports.len() as u64);
        for import in imports {
            write_varint(out, u64::from(interner.intern(&import.path)));
            write_varint(out, import.line as u64);
            let mut imp_flags = 0u8;
            if import.reexport {
                imp_flags |= IMPORT_REEXPORT;
            }
            if import.wildcard {
                imp_flags |= IMPORT_WILDCARD;
            }
            if import.namespace.is_some() {
                imp_flags |= IMPORT_NAMESPACE;
            }
            out.push(imp_flags);
            if let Some(ns) = &import.namespace {
                write_varint(out, u64::from(interner.intern(ns)));
            }
            write_varint(out, import.bindings.len() as u64);
            for (alias, name) in &import.bindings {
                write_varint(out, u64::from(interner.intern(alias)));
                write_varint(out, u64::from(interner.intern(name)));
            }
        }
    }

    fn decode_polyglot_imports(
        reader: &mut Reader<'_>,
        strings: &[String],
        label: &str,
    ) -> Result<Vec<polyglot::Import>> {
        let import_count = reader.read_usize()?;
        let mut imports = Vec::with_capacity(import_count.min(reader.remaining() / 4));
        for _ in 0..import_count {
            let path = reader.read_interned(strings)?;
            let line = reader.read_usize()?;
            let imp_flags = reader.read_u8()?;
            ensure!(
                imp_flags & !(IMPORT_REEXPORT | IMPORT_WILDCARD | IMPORT_NAMESPACE) == 0,
                "invalid {label} import flags {imp_flags}"
            );
            let namespace = if imp_flags & IMPORT_NAMESPACE != 0 {
                Some(reader.read_interned(strings)?)
            } else {
                None
            };
            let binding_count = reader.read_usize()?;
            let mut bindings = BTreeMap::new();
            for _ in 0..binding_count {
                let alias = reader.read_interned(strings)?;
                let name = reader.read_interned(strings)?;
                bindings.insert(alias, name);
            }
            imports.push(polyglot::Import {
                path,
                line,
                bindings,
                reexport: imp_flags & IMPORT_REEXPORT != 0,
                wildcard: imp_flags & IMPORT_WILDCARD != 0,
                namespace,
            });
        }
        Ok(imports)
    }

    fn encode_foreign<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        facts: &'a polyglot::Facts,
    ) {
        out.push(encode_grammar(facts.grammar));
        write_varint(out, facts.lines as u64);
        encode_polyglot_defs(out, interner, &facts.definitions);
        encode_polyglot_refs(out, interner, &facts.references, true);
        encode_polyglot_imports(out, interner, &facts.imports);

        write_varint(out, facts.routes.len() as u64);
        for route in &facts.routes {
            out.push(encode_opt_http_method(route.method));
            write_varint(out, u64::from(interner.intern(&route.path)));
            write_varint(out, route.handler as u64);
        }
    }

    fn decode_foreign(reader: &mut Reader<'_>, strings: &[String]) -> Result<polyglot::Facts> {
        let grammar = decode_grammar(reader.read_u8()?)?;
        let lines = reader.read_usize()?;
        let definitions = decode_polyglot_defs(reader, strings)?;
        let references = decode_polyglot_refs(reader, strings, definitions.len(), true, "foreign")?;
        let imports = decode_polyglot_imports(reader, strings, "foreign")?;

        let route_count = reader.read_usize()?;
        let mut routes = Vec::with_capacity(route_count.min(reader.remaining() / 3));
        for _ in 0..route_count {
            let method = decode_opt_http_method(reader.read_u8()?)?;
            let path = reader.read_interned(strings)?;
            let handler = reader.read_usize()?;
            ensure!(
                handler < definitions.len(),
                "invalid foreign route handler {handler}"
            );
            routes.push(polyglot::Route {
                method,
                path,
                handler,
            });
        }

        Ok(polyglot::Facts {
            import_ranges: Vec::new(),
            grammar,
            lines,
            definitions,
            references,
            imports,
            routes,
        })
    }

    fn encode_idl_language(language: IdlLanguage) -> u8 {
        match language {
            IdlLanguage::Protobuf => 0,
            IdlLanguage::GraphQl => 1,
            IdlLanguage::Prisma => 2,
            IdlLanguage::OpenApi => 3,
            IdlLanguage::AsyncApi => 4,
        }
    }

    fn decode_idl_language(tag: u8) -> Result<IdlLanguage> {
        Ok(match tag {
            0 => IdlLanguage::Protobuf,
            1 => IdlLanguage::GraphQl,
            2 => IdlLanguage::Prisma,
            3 => IdlLanguage::OpenApi,
            4 => IdlLanguage::AsyncApi,
            other => bail!("invalid idl language tag {other}"),
        })
    }

    fn encode_idl<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        facts: &'a idl_graph::IdlFacts,
    ) {
        out.push(encode_idl_language(facts.language));
        write_varint(out, facts.lines as u64);
        encode_polyglot_defs(out, interner, &facts.definitions);
        encode_polyglot_refs(out, interner, &facts.references, true);
        encode_polyglot_imports(out, interner, &facts.imports);
        write_varint(out, facts.routes.len() as u64);
        for route in &facts.routes {
            out.push(encode_opt_http_method(route.method));
            write_varint(out, u64::from(interner.intern(&route.path)));
            write_varint(out, route.handler as u64);
        }
        write_varint(out, facts.channel_addresses.len() as u64);
        for (owner, address) in &facts.channel_addresses {
            write_varint(out, *owner as u64);
            write_varint(out, u64::from(interner.intern(address)));
        }
    }

    fn decode_idl(reader: &mut Reader<'_>, strings: &[String]) -> Result<idl_graph::IdlFacts> {
        let language = decode_idl_language(reader.read_u8()?)?;
        let lines = reader.read_usize()?;
        let definitions = decode_polyglot_defs(reader, strings)?;
        let references = decode_polyglot_refs(reader, strings, definitions.len(), true, "idl")?;
        let imports = decode_polyglot_imports(reader, strings, "idl")?;
        let route_count = reader.read_usize()?;
        let mut routes = Vec::with_capacity(route_count.min(reader.remaining() / 3));
        for _ in 0..route_count {
            let method = decode_opt_http_method(reader.read_u8()?)?;
            let path = reader.read_interned(strings)?;
            let handler = reader.read_usize()?;
            ensure!(
                handler < definitions.len(),
                "invalid idl route handler {handler}"
            );
            routes.push(polyglot::Route {
                method,
                path,
                handler,
            });
        }
        let addr_count = reader.read_usize()?;
        let mut channel_addresses = Vec::with_capacity(addr_count.min(reader.remaining() / 2));
        for _ in 0..addr_count {
            let owner = reader.read_usize()?;
            let address = reader.read_interned(strings)?;
            ensure!(
                owner < definitions.len(),
                "invalid idl channel address owner {owner}"
            );
            channel_addresses.push((owner, address));
        }
        Ok(idl_graph::IdlFacts {
            language,
            lines,
            definitions,
            references,
            imports,
            routes,
            channel_addresses,
        })
    }

    fn encode_helm<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        facts: &'a polyglot::HelmFacts,
    ) {
        write_varint(out, u64::from(interner.intern(&facts.chart_root)));
        write_varint(out, facts.lines as u64);
        encode_polyglot_defs(out, interner, &facts.definitions);
        encode_polyglot_refs(out, interner, &facts.references, false);
    }

    fn decode_helm(reader: &mut Reader<'_>, strings: &[String]) -> Result<polyglot::HelmFacts> {
        let chart_root = reader.read_interned(strings)?;
        let lines = reader.read_usize()?;
        let definitions = decode_polyglot_defs(reader, strings)?;
        let references = decode_polyglot_refs(reader, strings, definitions.len(), false, "helm")?;
        Ok(polyglot::HelmFacts {
            chart_root,
            lines,
            definitions,
            references,
        })
    }

    fn encode_kind(kind: Kind) -> u8 {
        match kind {
            Kind::Call => 0,
            Kind::Method => 1,
            Kind::Reference => 2,
            Kind::Import => 3,
            Kind::Route => 4,
            Kind::Data => 5,
        }
    }

    fn decode_kind(tag: u8) -> Result<Kind> {
        Ok(match tag {
            0 => Kind::Call,
            1 => Kind::Method,
            2 => Kind::Reference,
            3 => Kind::Import,
            4 => Kind::Route,
            5 => Kind::Data,
            other => bail!("invalid kind tag {other}"),
        })
    }

    fn encode_grammar(grammar: Grammar) -> u8 {
        match grammar {
            Grammar::JavaScript => 0,
            Grammar::TypeScript => 1,
            Grammar::Tsx => 2,
            Grammar::Python => 3,
            Grammar::Go => 4,
            Grammar::Java => 5,
            Grammar::C => 6,
            Grammar::Cpp => 7,
            Grammar::CSharp => 8,
            Grammar::Ruby => 9,
            Grammar::Php => 10,
            Grammar::Bash => 11,
            Grammar::Sql => 12,
            Grammar::Kotlin => 13,
            Grammar::Swift => 14,
            Grammar::Scala => 15,
            Grammar::Dart => 16,
            Grammar::Hcl => 17,
            Grammar::Lua => 18,
            Grammar::Zig => 19,
            Grammar::Elixir => 20,
            Grammar::ObjectiveC => 21,
            Grammar::PowerShell => 22,
            Grammar::Julia => 23,
            Grammar::Groovy => 24,
            Grammar::Vue => 25,
            Grammar::Svelte => 26,
            Grammar::Astro => 27,
        }
    }

    fn decode_grammar(tag: u8) -> Result<Grammar> {
        Ok(match tag {
            0 => Grammar::JavaScript,
            1 => Grammar::TypeScript,
            2 => Grammar::Tsx,
            3 => Grammar::Python,
            4 => Grammar::Go,
            5 => Grammar::Java,
            6 => Grammar::C,
            7 => Grammar::Cpp,
            8 => Grammar::CSharp,
            9 => Grammar::Ruby,
            10 => Grammar::Php,
            11 => Grammar::Bash,
            12 => Grammar::Sql,
            13 => Grammar::Kotlin,
            14 => Grammar::Swift,
            15 => Grammar::Scala,
            16 => Grammar::Dart,
            17 => Grammar::Hcl,
            18 => Grammar::Lua,
            19 => Grammar::Zig,
            20 => Grammar::Elixir,
            21 => Grammar::ObjectiveC,
            22 => Grammar::PowerShell,
            23 => Grammar::Julia,
            24 => Grammar::Groovy,
            25 => Grammar::Vue,
            26 => Grammar::Svelte,
            27 => Grammar::Astro,
            other => bail!("invalid grammar tag {other}"),
        })
    }

    fn write_varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn write_zigzag(out: &mut Vec<u8>, value: i64) {
        let encoded = ((value << 1) ^ (value >> 63)) as u64;
        write_varint(out, encoded);
    }

    fn write_opt_usize(out: &mut Vec<u8>, value: Option<usize>) {
        match value {
            None => write_varint(out, 0),
            Some(index) => write_varint(out, (index as u64).saturating_add(1)),
        }
    }

    fn write_opt_interned<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        value: Option<&'a str>,
    ) {
        match value {
            None => write_varint(out, 0),
            Some(text) => write_varint(out, u64::from(interner.intern(text)) + 1),
        }
    }

    fn write_interned_slice<'a>(
        out: &mut Vec<u8>,
        interner: &mut Interner<'a>,
        values: &'a [String],
    ) {
        write_varint(out, values.len() as u64);
        for value in values {
            write_varint(out, u64::from(interner.intern(value)));
        }
    }

    fn write_raw_str(out: &mut Vec<u8>, value: &str) {
        write_varint(out, value.len() as u64);
        out.extend_from_slice(value.as_bytes());
    }

    fn checksum(bytes: &[u8]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            hash ^= u64::from_le_bytes(chunk);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for &byte in remainder {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    struct Reader<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Reader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, pos: 0 }
        }

        fn remaining(&self) -> usize {
            self.bytes.len().saturating_sub(self.pos)
        }

        fn take(&mut self, len: usize) -> Result<&'a [u8]> {
            let end = self
                .pos
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("index cache length overflow"))?;
            let slice = self
                .bytes
                .get(self.pos..end)
                .ok_or_else(|| anyhow::anyhow!("unexpected EOF in index cache"))?;
            self.pos = end;
            Ok(slice)
        }

        fn read_u8(&mut self) -> Result<u8> {
            Ok(self.take(1)?[0])
        }

        fn read_u32(&mut self) -> Result<u32> {
            Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
        }

        fn read_u64(&mut self) -> Result<u64> {
            Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
        }

        fn read_i64(&mut self) -> Result<i64> {
            Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
        }

        fn read_varint(&mut self) -> Result<u64> {
            let mut value = 0u64;
            let mut shift = 0u32;
            loop {
                let byte = self.read_u8()?;
                if shift == 63 && byte > 1 {
                    bail!("varint overflow in index cache");
                }
                value |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    return Ok(value);
                }
                shift += 7;
                if shift >= 64 {
                    bail!("varint overflow in index cache");
                }
            }
        }

        fn read_zigzag(&mut self) -> Result<i64> {
            let encoded = self.read_varint()?;
            Ok(((encoded >> 1) as i64) ^ -((encoded & 1) as i64))
        }

        fn read_usize(&mut self) -> Result<usize> {
            Ok(usize::try_from(self.read_varint()?)?)
        }

        fn read_opt_usize(&mut self) -> Result<Option<usize>> {
            match self.read_varint()? {
                0 => Ok(None),
                nonzero => Ok(Some(usize::try_from(nonzero - 1)?)),
            }
        }

        fn read_raw_string(&mut self) -> Result<String> {
            let len = self.read_usize()?;
            let slice = self.take(len)?;
            Ok(std::str::from_utf8(slice)?.to_owned())
        }

        fn read_interned(&mut self, strings: &[String]) -> Result<String> {
            let id = self.read_usize()?;
            strings
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("invalid string id {id} in index cache"))
        }

        fn read_opt_interned(&mut self, strings: &[String]) -> Result<Option<String>> {
            match self.read_varint()? {
                0 => Ok(None),
                nonzero => {
                    let id = usize::try_from(nonzero - 1)?;
                    strings
                        .get(id)
                        .cloned()
                        .map(Some)
                        .ok_or_else(|| anyhow::anyhow!("invalid string id {id} in index cache"))
                }
            }
        }

        fn read_interned_vec(&mut self, strings: &[String], len: usize) -> Result<Vec<String>> {
            let mut out = Vec::with_capacity(len.min(self.remaining()));
            for _ in 0..len {
                out.push(self.read_interned(strings)?);
            }
            Ok(out)
        }

        fn read_interned_slice(&mut self, strings: &[String]) -> Result<Vec<String>> {
            let len = self.read_usize()?;
            self.read_interned_vec(strings, len)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_workspace(root: &Path) -> Workspace {
        let root = root.canonicalize().unwrap();
        Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root,
        }
    }

    fn sample_cache() -> Cache {
        let mut files = BTreeMap::new();
        files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "a".repeat(64),
                syntax: Syntax {
                    use_ranges: Vec::new(),
                    symbols: vec![
                        rust_syntax::Symbol {
                            bytes: 0..0,
                            name: "alpha".into(),
                            path: vec!["alpha".into()],
                            kind: "function".into(),
                            start: 1,
                            end: 10,
                            declaration: 1,
                            test: false,
                        },
                        rust_syntax::Symbol {
                            bytes: 0..0,
                            name: "test_alpha".into(),
                            path: vec!["tests".into(), "test_alpha".into()],
                            kind: "function".into(),
                            start: 12,
                            end: 18,
                            declaration: 13,
                            test: true,
                        },
                        rust_syntax::Symbol {
                            bytes: 0..0,
                            name: "Report".into(),
                            path: vec!["Report".into()],
                            kind: "struct".into(),
                            start: 20,
                            end: 22,
                            declaration: 20,
                            test: false,
                        },
                        rust_syntax::Symbol {
                            bytes: 0..0,
                            name: "fmt".into(),
                            path: vec!["Report".into(), "fmt".into()],
                            kind: "method".into(),
                            start: 24,
                            end: 26,
                            declaration: 24,
                            test: false,
                        },
                        rust_syntax::Symbol {
                            bytes: 0..0,
                            name: "Scanner".into(),
                            path: vec!["Scanner".into()],
                            kind: "trait".into(),
                            start: 28,
                            end: 30,
                            declaration: 28,
                            test: false,
                        },
                    ],
                    references: vec![
                        Reference {
                            path: vec!["alpha".into()],
                            module: vec!["tests".into()],
                            from: Some(1),
                            kind: Kind::Call,
                            line: 15,
                            inferred_receiver: false,
                        },
                        Reference {
                            path: vec![
                                "crate".into(),
                                "alpha".into(),
                                "extra".into(),
                                "deep".into(),
                            ],
                            module: vec!["tests".into()],
                            from: Some(1),
                            kind: Kind::Method,
                            line: 14,
                            inferred_receiver: true,
                        },
                        Reference {
                            path: vec!["Vec".into(), "new".into()],
                            module: Vec::new(),
                            from: None,
                            kind: Kind::Reference,
                            line: 5,
                            inferred_receiver: false,
                        },
                    ],
                    imports: vec![Import {
                        module: vec!["tests".into()],
                        from: Some(1),
                        alias: Some("a".into()),
                        path: vec!["super".into(), "alpha".into()],
                    }],
                    modules: vec![rust_syntax::ModuleFile {
                        path: vec!["sub".into()],
                        override_path: Some("alt/sub.rs".into()),
                    }],
                    symbol_types: vec![rust_syntax::SymbolType {
                        symbol: 0,
                        module_len: 0,
                        ty: TypeRef {
                            path: vec!["alpha".into()],
                            wrappers: vec![Wrapper::Fallible],
                            key: None,
                            err: Some(Box::new(TypeRef {
                                path: vec!["err_ty".into()],
                                wrappers: Vec::new(),
                                key: None,
                                err: None,
                                bounds: Vec::new(),
                                is_async: false,
                            })),
                            bounds: vec![vec!["Scanner".into()]],
                            is_async: true,
                        },
                    }],
                    fields: vec![rust_syntax::Field {
                        owner: 0,
                        name: "inner".into(),
                        ty: TypeRef {
                            path: vec!["alpha".into()],
                            wrappers: Vec::new(),
                            key: None,
                            err: None,
                            bounds: Vec::new(),
                            is_async: false,
                        },
                    }],
                    receivers: vec![ReceiverChain {
                        reference: 1,
                        root: ReceiverRoot::CallWithArg {
                            path: vec!["alpha".into()],
                            arg: Box::new(ReceiverExpr {
                                root: ReceiverRoot::Type(TypeRef {
                                    path: vec!["alpha".into()],
                                    wrappers: vec![Wrapper::Mutex],
                                    key: None,
                                    err: None,
                                    bounds: vec![vec!["Scanner".into()]],
                                    is_async: false,
                                }),
                                steps: Vec::new(),
                            }),
                        },
                        steps: vec![
                            ReceiverStep::Await,
                            ReceiverStep::Unwrap,
                            ReceiverStep::Field("inner".into()),
                            ReceiverStep::Method("run".into()),
                        ],
                    }],
                    passthroughs: vec![GenericPassthrough {
                        symbol: 0,
                        param_wrappers: vec![Wrapper::Mutex],
                        return_wrappers: vec![Wrapper::Guard],
                        is_async: false,
                    }],
                    routes: vec![
                        rust_syntax::RustRoute {
                            method: Some(HttpMethod::Get),
                            path: "/api/alpha".into(),
                            handler: RouteHandler::Symbol(0),
                        },
                        rust_syntax::RustRoute {
                            method: Some(HttpMethod::Post),
                            path: "/api/alpha/:param".into(),
                            handler: RouteHandler::Path {
                                module: vec!["tests".into()],
                                from: Some(1),
                                path: vec!["super".into(), "alpha".into()],
                            },
                        },
                    ],
                    trait_impls: vec![rust_syntax::TraitImpl {
                        module: Vec::new(),
                        from: None,
                        trait_path: vec!["std".into(), "fmt".into(), "Display".into()],
                        target_path: vec!["Report".into()],
                        methods: vec![3],
                    }],
                    trait_supertraits: vec![rust_syntax::TraitSupertrait {
                        trait_symbol: 4,
                        supertrait_path: vec!["Base".into()],
                    }],
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::new("pub fn alpha() { test_alpha(); }"),
                stamp: Some(FileStamp {
                    device: 42,
                    inode: 99,
                    bytes: 128,
                    modified: (1_700_000_000, 123_456),
                    changed: (1_700_000_001, 654_321),
                }),
            },
        );
        files.insert(
            "web/app.ts".into(),
            Parsed {
                digest: "b".repeat(64),
                syntax: Syntax::default(),
                error: Some("syntax note".into()),
                foreign: Some(polyglot::Facts {
                    import_ranges: Vec::new(),
                    grammar: Grammar::TypeScript,
                    lines: 42,
                    definitions: vec![polyglot::Definition {
                        bytes: 0..0,
                        signature_start: 0,
                        header_end: 0,
                        name: "handleOrder".into(),
                        kind: "function".into(),
                        path: "handleOrder".into(),
                        start: 3,
                        end: 20,
                        declaration: 3,
                        test: false,
                    }],
                    references: vec![
                        polyglot::Reference {
                            qualifier: Some("OrderService".into()),
                            target: Some(0),
                            name: "/orders".into(),
                            from: Some(0),
                            line: 10,
                            kind: Kind::Route,
                        },
                        polyglot::Reference {
                            qualifier: None,
                            target: None,
                            name: "orders".into(),
                            from: None,
                            line: 8,
                            kind: Kind::Data,
                        },
                    ],
                    imports: vec![
                        polyglot::Import {
                            path: "./db".into(),
                            line: 1,
                            bindings: BTreeMap::from([("db".into(), "connect".into())]),
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        },
                        polyglot::Import {
                            path: "./shared".into(),
                            line: 2,
                            bindings: BTreeMap::new(),
                            reexport: true,
                            wildcard: true,
                            namespace: Some("shared".into()),
                        },
                    ],
                    routes: vec![polyglot::Route {
                        method: Some(HttpMethod::Post),
                        path: "/orders".into(),
                        handler: 0,
                    }],
                }),
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::from([(0, "billing".to_owned())]),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        files.insert(
            "events/asyncapi.yaml".into(),
            Parsed {
                digest: "c".repeat(64),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: None,
                idl: Some(idl_graph::IdlFacts {
                    language: IdlLanguage::AsyncApi,
                    lines: 24,
                    definitions: vec![
                        polyglot::Definition {
                            bytes: 0..0,
                            signature_start: 0,
                            header_end: 0,
                            name: "ordersCreated".into(),
                            kind: "channel".into(),
                            path: "ordersCreated".into(),
                            start: 4,
                            end: 9,
                            declaration: 4,
                            test: false,
                        },
                        polyglot::Definition {
                            bytes: 0..0,
                            signature_start: 0,
                            header_end: 0,
                            name: "sendOrderCreated".into(),
                            kind: "operation".into(),
                            path: "sendOrderCreated".into(),
                            start: 11,
                            end: 15,
                            declaration: 11,
                            test: false,
                        },
                        polyglot::Definition {
                            bytes: 0..0,
                            signature_start: 0,
                            header_end: 0,
                            name: "OrderCreatedEvent".into(),
                            kind: "schema".into(),
                            path: "OrderCreatedEvent".into(),
                            start: 18,
                            end: 24,
                            declaration: 18,
                            test: false,
                        },
                    ],
                    references: vec![
                        polyglot::Reference {
                            qualifier: None,
                            target: Some(0),
                            name: "ordersCreated".into(),
                            from: Some(1),
                            line: 13,
                            kind: Kind::Reference,
                        },
                        polyglot::Reference {
                            qualifier: Some("./common.yaml#schema".into()),
                            target: None,
                            name: "Money".into(),
                            from: Some(2),
                            line: 22,
                            kind: Kind::Reference,
                        },
                    ],
                    imports: vec![polyglot::Import {
                        path: "./common.yaml".into(),
                        line: 22,
                        bindings: BTreeMap::new(),
                        reexport: false,
                        wildcard: false,
                        namespace: None,
                    }],
                    routes: Vec::new(),
                    channel_addresses: vec![(0, "orders.created".into())],
                }),
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::new("asyncapi: 3.0.0\nchannels:\n  ordersCreated:\n"),
                stamp: None,
            },
        );
        let mut skipped_binaries = BTreeMap::new();
        skipped_binaries.insert(
            "assets/logo.png".into(),
            FileStamp {
                device: 42,
                inode: 101,
                bytes: 4096,
                modified: (1_700_000_010, 111_222),
                changed: (1_700_000_010, 111_222),
            },
        );
        skipped_binaries.insert(
            "assets/font.woff2".into(),
            FileStamp {
                device: 42,
                inode: 102,
                bytes: 16384,
                modified: (1_700_000_020, 333_444),
                changed: (1_700_000_021, 555_666),
            },
        );
        Cache {
            version: VERSION,
            files,
            skipped_binaries,
        }
    }

    #[test]
    fn binary_cache_round_trips_losslessly() {
        let original = sample_cache();
        let manifests_raw = BTreeMap::new();
        let (assembled, _) = Index::assemble(
            &original,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let bytes = binary::encode(&original, &manifests_raw, &assembled);
        let sections = binary::split_sections(&bytes).unwrap();
        assert_eq!(sections.version, VERSION);
        let decoded = binary::decode_raw_cache(sections.raw).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        let (metas, skipped_binaries, graph_bytes) =
            binary::decode_file_metas(sections.fast).unwrap();
        assert_eq!(metas.len(), original.files.len());
        let expected_skipped: HashMap<String, FileStamp> = original
            .skipped_binaries
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        assert_eq!(skipped_binaries, expected_skipped);
        let (defs, edges, by_name, ext_trait_impls) = binary::decode_graph(graph_bytes).unwrap();
        assert_eq!(defs.len(), assembled.definitions.len());
        assert_eq!(edges.len(), assembled.edges.len());
        assert_eq!(by_name, assembled.by_name);
        assert!(!assembled.external_trait_impls.is_empty());
        assert_eq!(ext_trait_impls, assembled.external_trait_impls);

        // Corrupt-bounds checks on Section 1 skipped-binary table:
        // 1. Huge skipped_count with no remaining bytes must fail before allocating.
        let mut huge_count = vec![0u8]; // 0 file metas
        huge_count.extend_from_slice(&[0xff, 0xff, 0xff, 0x7f]); // varint 268_435_455
        let err = binary::decode_file_metas(&huge_count)
            .err()
            .expect("oversized skipped binary count must fail");
        assert!(err.to_string().contains("exceeds remaining"), "{err:#}");

        // 2. Truncated FileStamp inside a skipped-binary entry must fail cleanly.
        let mut truncated_stamp = vec![0u8, 1u8, 5u8]; // 0 metas, 1 skipped, len=5
        truncated_stamp.extend_from_slice(b"a.png");
        truncated_stamp.extend_from_slice(&[0u8; 20]); // only 20 of 56 stamp bytes
        assert!(binary::decode_file_metas(&truncated_stamp).is_err());

        // 3. Empty skipped-binary path must be rejected.
        let mut empty_path = vec![0u8, 1u8, 0u8]; // 0 metas, 1 skipped, len=0
        empty_path.extend_from_slice(&[0u8; 64]);
        let err = binary::decode_file_metas(&empty_path)
            .err()
            .expect("empty skipped binary path must fail");
        assert!(err.to_string().contains("empty skipped binary"), "{err:#}");

        // 4. Duplicate skipped-binary path must be rejected.
        let mut dup_path = vec![0u8, 2u8]; // 0 metas, 2 skipped
        for _ in 0..2 {
            dup_path.push(5);
            dup_path.extend_from_slice(b"a.png");
            dup_path.extend_from_slice(&[1u8; 56]);
        }
        let err = binary::decode_file_metas(&dup_path)
            .err()
            .expect("duplicate skipped binary path must fail");
        assert!(
            err.to_string().contains("duplicate skipped binary"),
            "{err:#}"
        );
    }

    #[test]
    fn corrupt_or_wrong_version_binary_cache_falls_back_to_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn helper() -> u32 { 1 }\npub fn entry() -> u32 { helper() }\n",
        )
        .unwrap();
        let ws = test_workspace(root);
        let first = Index::open(&ws).unwrap();
        assert_eq!(first.refresh.parsed, 1);

        let bin = ws.state.join("index.bin");
        let valid = fs::read(&bin).unwrap();
        let mut flipped = valid.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0xff;
        let mut wrong_ver = sample_cache();
        wrong_ver.version = VERSION + 1;
        let (wrong_idx, _) = Index::assemble(
            &wrong_ver,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let wrong_ver_bytes = binary::encode(&wrong_ver, &BTreeMap::new(), &wrong_idx);
        let mut trailing = valid.clone();
        trailing.push(0);

        for bad in [
            b"NOPE".to_vec(),
            valid[..valid.len() / 2].to_vec(),
            flipped,
            trailing,
            wrong_ver_bytes,
        ] {
            assert!(
                !binary::split_sections(&bad).is_ok_and(|sections| sections.version == VERSION)
            );
            fs::write(&bin, &bad).unwrap();
            let rebuilt = Index::open(&ws).unwrap();
            assert_eq!(rebuilt.refresh.parsed, 1);
            assert_eq!(rebuilt.refresh.reused, 0);
            assert_eq!(rebuilt.definitions.len(), first.definitions.len());
            assert_eq!(rebuilt.edges.len(), first.edges.len());
            // Rebuilt cache is valid again for subsequent warm opens.
            let warm = Index::open(&ws).unwrap();
            assert_eq!(warm.refresh.parsed, 0);
            assert_eq!(warm.refresh.reused, 1);
        }
    }

    #[test]
    fn warm_open_caches_binary_stamps_skips_reread_and_invalidates_on_source_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"bin_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn live() -> u32 { 1 }\n").unwrap();
        // Binary file with NUL bytes (PNG header + payload) and invalid UTF-8 file.
        fs::write(
            root.join("assets/logo.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01\x02\x03",
        )
        .unwrap();
        fs::write(
            root.join("src/was_binary.rs"),
            [0xff, 0xfe, 0xfd, 0x00, 0x01, 0x02],
        )
        .unwrap();

        let ws = test_workspace(&root);
        let fresh = Index::open(&ws).unwrap();
        assert_eq!(fresh.refresh.parsed, 1);
        assert!(fresh.select("live").is_ok());
        assert!(!fresh.files.contains_key("assets/logo.png"));
        assert!(!fresh.files.contains_key("src/was_binary.rs"));

        let bin_path = ws.state.join("index.bin");
        let saved_bytes = fs::read(&bin_path).unwrap();
        let sections = binary::split_sections(&saved_bytes).unwrap();
        let (_, skipped_binaries, _) = binary::decode_file_metas(sections.fast).unwrap();
        let logo_stamp = file_stamp(&fs::symlink_metadata(root.join("assets/logo.png")).unwrap());
        let bad_stamp = file_stamp(&fs::symlink_metadata(root.join("src/was_binary.rs")).unwrap());
        if let (Some(logo_stamp), Some(bad_stamp)) = (logo_stamp, bad_stamp) {
            assert_eq!(
                skipped_binaries.get("assets/logo.png").copied(),
                Some(logo_stamp)
            );
            assert_eq!(
                skipped_binaries.get("src/was_binary.rs").copied(),
                Some(bad_stamp)
            );
        }

        // Warm reopen must not rewrite `index.bin` or trigger a dirty rebuild.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(warm.refresh.reused, 1);
        assert!(warm.refresh.skipped.is_empty());
        assert_eq!(fs::read(&bin_path).unwrap(), saved_bytes);

        // Prove warm `try_fast_open` does ZERO `fs::read` on a cached binary file:
        // create an unreadable (0o000) file and seed its exact `FileStamp` into
        // Section 1 `skipped_binaries`. If `try_fast_open` tried to read it, it
        // would record an `unreadable:` error in `refresh.skipped`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret_bin = root.join("assets/unreadable.bin");
            fs::write(&secret_bin, b"\x00\xffsecret").unwrap();
            fs::set_permissions(&secret_bin, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&secret_bin).is_err()
                && let Some(secret_stamp) = file_stamp(&fs::symlink_metadata(&secret_bin).unwrap())
            {
                let mut seeded_cache = binary::decode_raw_cache(sections.raw).unwrap();
                seeded_cache
                    .skipped_binaries
                    .insert("assets/unreadable.bin".into(), secret_stamp);
                let seeded_bytes = binary::encode(&seeded_cache, &BTreeMap::new(), &fresh);
                fs::write(&bin_path, &seeded_bytes).unwrap();

                let warm_no_read = Index::open(&ws).unwrap();
                assert_eq!(warm_no_read.refresh.parsed, 0);
                assert_eq!(warm_no_read.refresh.reused, 1);
                assert!(
                    warm_no_read.refresh.skipped.is_empty(),
                    "cached skipped binary must not be fs::read: {:?}",
                    warm_no_read.refresh.skipped
                );
            }
            fs::set_permissions(&secret_bin, fs::Permissions::from_mode(0o644)).unwrap();
            fs::remove_file(&secret_bin).unwrap();
            fs::write(&bin_path, &saved_bytes).unwrap();
        }

        // Replacing a previously skipped binary file with valid UTF-8 source must
        // invalidate its skipped stamp, index the new symbol, and remove it from
        // `skipped_binaries`.
        fs::write(
            root.join("src/was_binary.rs"),
            "pub fn from_former_binary() -> u32 { 42 }\n",
        )
        .unwrap();
        let converted = Index::open(&ws).unwrap();
        assert_eq!(converted.refresh.parsed, 1);
        assert!(converted.files.contains_key("src/was_binary.rs"));
        assert!(converted.select("from_former_binary").is_ok());
        let after_convert = fs::read(&bin_path).unwrap();
        let after_sections = binary::split_sections(&after_convert).unwrap();
        let (_, skipped_after_convert, _) = binary::decode_file_metas(after_sections.fast).unwrap();
        assert!(!skipped_after_convert.contains_key("src/was_binary.rs"));
        if let Some(logo_stamp) = logo_stamp {
            assert_eq!(
                skipped_after_convert.get("assets/logo.png").copied(),
                Some(logo_stamp)
            );
        }

        // Deleting a cached binary file stays clean on warm open and is dropped on
        // the next rebuild.
        fs::remove_file(root.join("assets/logo.png")).unwrap();
        let warm_after_delete = Index::open(&ws).unwrap();
        assert_eq!(warm_after_delete.refresh.parsed, 0);
        fs::write(root.join("src/lib.rs"), "pub fn live() -> u32 { 2 }\n").unwrap();
        let rebuilt = Index::open(&ws).unwrap();
        assert_eq!(rebuilt.refresh.parsed, 1);
        let rebuilt_bytes = fs::read(&bin_path).unwrap();
        let rebuilt_sections = binary::split_sections(&rebuilt_bytes).unwrap();
        let (_, skipped_after_rebuild, _) =
            binary::decode_file_metas(rebuilt_sections.fast).unwrap();
        assert!(skipped_after_rebuild.is_empty());
        let decoded_raw = binary::decode_raw_cache(rebuilt_sections.raw).unwrap();
        assert!(decoded_raw.skipped_binaries.is_empty());
    }

    #[test]
    fn fast_path_validator_rejects_symlinks_and_preserves_unicode_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let outside = base.join("outside");
        let root = base.join("repo");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(
            outside.join("secret.rs"),
            "pub fn leaked_secret() -> u32 { 99 }\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"sym_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn safe_fn() -> u32 { 1 }\n").unwrap();
        fs::write(
            root.join("src/nested/mod_a.rs"),
            "pub fn nested_fn() -> u32 { 3 }\n",
        )
        .unwrap();
        let decomposed = "src/re\u{301}sume\u{301}.rs";
        let precomposed = "src/r\u{e9}sum\u{e9}.rs";
        fs::write(root.join(decomposed), "pub fn unicode_fn() -> u32 { 2 }\n").unwrap();

        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "init",
        ]);

        let ws = test_workspace(&root);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.rs"), root.join("src/ext_link.rs"))
                .unwrap();
            std::os::unix::fs::symlink("lib.rs", root.join("src/int_link.rs")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("ext_dir")).unwrap();
            std::os::unix::fs::symlink("src", root.join("int_dir")).unwrap();
        }

        // Direct FastPathValidator checks: accepts normal files & Unicode paths,
        // caches validated dirs, and strictly rejects traversal and symlinks.
        let mut validator = FastPathValidator::new(&ws);
        assert!(matches!(
            validator.validate("src/lib.rs"),
            FastPathCheck::File(_, _)
        ));
        assert!(matches!(
            validator.validate("src/nested/mod_a.rs"),
            FastPathCheck::File(_, _)
        ));
        assert!(matches!(
            validator.validate(decomposed),
            FastPathCheck::File(_, _)
        ));
        if ws.source_path(precomposed).is_ok() {
            assert!(matches!(
                validator.validate(precomposed),
                FastPathCheck::File(_, _)
            ));
        }
        assert_eq!(validator.validated_dirs.get(Path::new("src")), Some(&true));
        assert_eq!(
            validator.validated_dirs.get(Path::new("src/nested")),
            Some(&true)
        );
        for bad in [
            "",
            "../outside/secret.rs",
            "./src/lib.rs",
            "/etc/passwd",
            "src",
        ] {
            assert!(
                matches!(validator.validate(bad), FastPathCheck::Skip),
                "expected reject for {bad:?}"
            );
        }
        #[cfg(unix)]
        {
            for sym in [
                "src/ext_link.rs",
                "src/int_link.rs",
                "ext_dir/secret.rs",
                "int_dir/lib.rs",
            ] {
                assert!(
                    matches!(validator.validate(sym), FastPathCheck::Skip),
                    "expected symlink reject for {sym:?}"
                );
            }
            assert_eq!(
                validator.validated_dirs.get(Path::new("ext_dir")),
                Some(&false)
            );
            assert_eq!(
                validator.validated_dirs.get(Path::new("int_dir")),
                Some(&false)
            );
        }

        // Cold + warm `Index::open` index normal & Unicode files and never follow symlinks.
        let fresh = Index::open(&ws).unwrap();
        assert_eq!(fresh.refresh.parsed, 3);
        assert!(fresh.select("safe_fn").is_ok());
        assert!(fresh.select("nested_fn").is_ok());
        assert!(fresh.select("unicode_fn").is_ok());
        assert!(fresh.select("leaked_secret").is_err());

        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(warm.refresh.reused, 3);
        assert!(warm.select("unicode_fn").is_ok());
        assert!(warm.select("leaked_secret").is_err());

        // Swapping a previously indexed regular file OR directory for a symlink must
        // invalidate warm open and drop those paths on rebuild.
        #[cfg(unix)]
        {
            fs::remove_file(root.join("src/lib.rs")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.rs"), root.join("src/lib.rs")).unwrap();
            let after_file_swap = Index::open(&ws).unwrap();
            assert!(!after_file_swap.files.contains_key("src/lib.rs"));
            assert!(after_file_swap.select("safe_fn").is_err());
            assert!(after_file_swap.select("leaked_secret").is_err());

            fs::remove_dir_all(root.join("src/nested")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("src/nested")).unwrap();
            let after_dir_swap = Index::open(&ws).unwrap();
            assert!(!after_dir_swap.files.contains_key("src/nested/mod_a.rs"));
            assert!(after_dir_swap.select("nested_fn").is_err());
            assert!(after_dir_swap.select("leaked_secret").is_err());
        }
    }

    #[test]
    fn warm_open_matches_fresh_build_and_skips_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "mod inner;\npub fn run() -> u32 { inner::work() }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/inner.rs"),
            "pub fn work() -> u32 { 7 }\n#[test]\nfn checks_work() { assert_eq!(work(), 7); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/app.py"),
            "def greet():\n    return 1\ndef main():\n    return greet()\n",
        )
        .unwrap();

        let ws = test_workspace(root);
        let fresh = Index::open(&ws).unwrap();
        assert_eq!(fresh.refresh.parsed, 3);
        let bin_path = ws.state.join("index.bin");
        let json_path = ws.state.join("index.json");
        assert!(bin_path.is_file());
        assert!(json_path.is_file());
        let saved_bytes = fs::read(&bin_path).unwrap();

        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(warm.refresh.reused, 3);
        assert_eq!(fs::read(&bin_path).unwrap(), saved_bytes);

        fn defs(idx: &Index) -> Vec<(&str, &str, &Location, usize, bool)> {
            idx.definitions
                .iter()
                .map(|d| {
                    (
                        d.qualified.as_str(),
                        d.kind.as_str(),
                        &d.location,
                        d.declaration,
                        d.test,
                    )
                })
                .collect()
        }
        fn edges(idx: &Index) -> Vec<(Option<usize>, usize, Kind, &Location, bool)> {
            idx.edges
                .iter()
                .map(|e| (e.from, e.to, e.kind, &e.location, e.inferred))
                .collect()
        }
        assert_eq!(defs(&warm), defs(&fresh));
        assert_eq!(edges(&warm), edges(&fresh));
        assert_eq!(warm.by_file, fresh.by_file);
        assert_eq!(warm.by_name, fresh.by_name);
        assert_eq!(warm.incoming, fresh.incoming);
        assert_eq!(warm.outgoing, fresh.outgoing);
        assert_eq!(warm.errors, fresh.errors);
        assert_eq!(warm.files, fresh.files);
        // Lazy source preserves grammar, rust_paths_at, and with_removed.
        assert_eq!(warm.grammar("src/app.py"), Some(Grammar::Python));
        assert_eq!(
            warm.rust_paths_at("src/lib.rs", 2),
            fresh.rust_paths_at("src/lib.rs", 2)
        );
        let (rebuilt_warm, _) = warm.with_removed(&[], &[]).unwrap();
        assert_eq!(defs(&rebuilt_warm), defs(&fresh));
        assert_eq!(edges(&rebuilt_warm), edges(&fresh));
    }

    #[test]
    fn migrates_legacy_json_cache_without_reparsing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ping() -> u32 { 1 }\n").unwrap();

        let ws = test_workspace(root);
        let first = Index::open(&ws).unwrap();
        assert_eq!(first.refresh.parsed, 1);

        // Simulate a legacy repo that only has full JSON in `.justless/index.json`.
        let legacy_json =
            serde_json::to_vec(first.source.as_ref().unwrap().load().unwrap().0).unwrap();
        fs::remove_file(ws.state.join("index.bin")).unwrap();
        fs::write(ws.state.join("index.json"), &legacy_json).unwrap();

        let migrated = Index::open(&ws).unwrap();
        assert_eq!(migrated.refresh.parsed, 0);
        assert_eq!(migrated.refresh.reused, 1);
        assert!(ws.state.join("index.bin").is_file());
        assert!(
            fs::metadata(ws.state.join("index.json")).unwrap().len() < legacy_json.len() as u64
        );
    }

    #[test]
    fn linked_worktree_seeds_warm_cache_read_only_and_writes_only_local_state() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let primary = base.join("primary");
        let worktree = base.join("agent-wt");
        fs::create_dir_all(primary.join("src")).unwrap();

        let git = |cwd: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };

        let cargo_toml = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let shared_rs = "pub fn stable() -> u32 { 42 }\n";
        let primary_main = "mod shared;\npub fn run() -> u32 { shared::stable() }\n";
        let worktree_main = "mod shared;\npub fn run() -> u32 { shared::stable() + 1 }\n";

        fs::write(primary.join("Cargo.toml"), cargo_toml).unwrap();
        fs::write(primary.join("src/shared.rs"), shared_rs).unwrap();
        fs::write(primary.join("src/lib.rs"), primary_main).unwrap();

        git(&primary, &["init", "-q"]);
        git(&primary, &["add", "."]);
        git(
            &primary,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-seed",
                worktree.to_str().unwrap(),
            ],
        );
        fs::write(worktree.join("src/lib.rs"), worktree_main).unwrap();

        let primary_ws = test_workspace(&primary);
        let primary_idx = Index::open(&primary_ws).unwrap();
        assert_eq!(primary_idx.refresh.parsed, 2);
        let primary_bin_before = fs::read(primary_ws.state.join("index.bin")).unwrap();
        let primary_json_before = fs::read(primary_ws.state.join("index.json")).unwrap();

        // First open in linked worktree has no local index.bin yet: it seeds
        // `src/shared.rs` from primary (reused via digest!) and parses only the
        // modified `src/lib.rs`, writing only to `worktree/.justless/`.
        let wt_ws = test_workspace(&worktree);
        assert!(wt_ws.is_linked_worktree());
        assert_eq!(
            wt_ws.shared_worktree_state_dir(),
            Some(primary_ws.state.clone())
        );
        assert!(!wt_ws.state.join("index.bin").exists());
        let wt_idx = Index::open(&wt_ws).unwrap();
        assert_eq!(wt_idx.refresh.reused, 1, "unchanged file should reuse seed");
        assert_eq!(wt_idx.refresh.parsed, 1, "modified file should reparse");
        assert!(wt_ws.state.join("index.bin").is_file());
        assert!(wt_ws.state.join("index.json").is_file());
        assert_eq!(
            fs::read(primary_ws.state.join("index.bin")).unwrap(),
            primary_bin_before,
            "primary index.bin must never be mutated"
        );
        assert_eq!(
            fs::read(primary_ws.state.join("index.json")).unwrap(),
            primary_json_before,
            "primary index.json must never be mutated"
        );

        // Subsequent open in the worktree uses its own local fast path.
        let wt_warm = Index::open(&wt_ws).unwrap();
        assert_eq!(wt_warm.refresh.parsed, 0);
        assert_eq!(wt_warm.refresh.reused, 2);
    }

    /// The definitions `from` links to, by qualified name, with whether each
    /// link is inferred.
    fn links_from(index: &Index, from: &str) -> Vec<(String, bool)> {
        let id = index.select(from).unwrap();
        index
            .outgoing(id)
            .map(|edge| (index.definitions[edge.to].qualified.clone(), edge.inferred))
            .collect()
    }

    #[test]
    fn foreign_links_follow_receiver_types_local_scopes_and_nested_types() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (path, text) in [
            (
                "web/svc.ts",
                concat!(
                    "export interface Svc { run(): void; stop: (code: number) => void }\n",
                    "export type Port = { cb: () => void };\n",
                    "export class Impl { start() {} }\n",
                ),
            ),
            (
                "web/use.ts",
                concat!(
                    "import { Svc, Port } from \"./svc\";\n",
                    "export function useIt(svc: Svc, obj: any, port: Port) {\n",
                    "  svc.run();\n",
                    "  obj.stop(1);\n",
                    "  port.cb();\n",
                    "  obj.start();\n",
                    "}\n",
                ),
            ),
            ("app/__init__.py", ""),
            ("app/helpers.py", "def load():\n    return 2\n"),
            (
                "app/tasks.py",
                concat!(
                    "from app.helpers import load\n",
                    "\n",
                    "def run(load):\n",
                    "    return load()\n",
                    "\n",
                    "def outer():\n",
                    "    def load():\n",
                    "        return 1\n",
                    "    return load()\n",
                    "\n",
                    "def plain():\n",
                    "    return load()\n",
                ),
            ),
            (
                "Shop.cs",
                concat!(
                    "namespace App.Shop {\n",
                    "  public class Outer {\n",
                    "    public class Inner {}\n",
                    "    public void Use() { var a = new Inner(); }\n",
                    "  }\n",
                    "  public class Inner {}\n",
                    "  public class Other {\n",
                    "    public void F() { var c = new Inner(); var d = new Outer.Inner(); }\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "shapes.cpp",
                "class Shape {};\nclass Circle : public Shape {};\n",
            ),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let index = Index::open(&test_workspace(root)).unwrap();

        // A typed receiver links to its type's member; an untyped one never
        // guesses an interface or type alias member, but still finds a class's.
        let ts = links_from(&index, "web/use.ts::useIt");
        assert!(
            ts.contains(&("web/svc.ts::Svc::run".into(), false)),
            "{ts:?}"
        );
        assert!(
            ts.contains(&("web/svc.ts::Port::cb".into(), false)),
            "{ts:?}"
        );
        assert!(!ts.iter().any(|(to, _)| to.ends_with("::stop")), "{ts:?}");
        assert!(
            ts.contains(&("web/svc.ts::Impl::start".into(), true)),
            "{ts:?}"
        );

        // A parameter calls no definition; a nested `def` is the one called.
        let run = links_from(&index, "app/tasks.py::run");
        assert!(!run.iter().any(|(to, _)| to.ends_with("::load")), "{run:?}");
        let outer = links_from(&index, "app/tasks.py::outer");
        assert!(
            outer.contains(&("app/tasks.py::outer::load".into(), false)),
            "{outer:?}"
        );
        assert!(
            !outer.iter().any(|(to, _)| to == "app/helpers.py::load"),
            "{outer:?}"
        );
        let plain = links_from(&index, "app/tasks.py::plain");
        assert!(
            plain.iter().any(|(to, _)| to == "app/helpers.py::load"),
            "{plain:?}"
        );

        // A nested type is named through its enclosing type, inside and out.
        let inside = links_from(&index, "Shop.cs::App.Shop::Outer::Use");
        assert!(
            inside
                .iter()
                .any(|(to, _)| to == "Shop.cs::App.Shop::Outer::Inner"),
            "{inside:?}"
        );
        let outside = links_from(&index, "Shop.cs::App.Shop::Other::F");
        for expected in [
            "Shop.cs::App.Shop::Inner",
            "Shop.cs::App.Shop::Outer::Inner",
        ] {
            assert!(outside.iter().any(|(to, _)| to == expected), "{outside:?}");
        }
        let nested = index.select("Outer.Inner").unwrap();
        assert_eq!(
            index.definitions[nested].qualified,
            "Shop.cs::App.Shop::Outer::Inner"
        );
        assert_eq!(index.select_all("Inner").len(), 2);

        // A C++ base class is a link from the class deriving from it.
        let circle = links_from(&index, "shapes.cpp::Circle");
        assert!(
            circle.iter().any(|(to, _)| to == "shapes.cpp::Shape"),
            "{circle:?}"
        );
    }

    #[test]
    fn helm_chart_links_values_and_helpers_while_ignoring_plain_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("charts/app/templates")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();

        fs::write(
            root.join("charts/app/Chart.yaml"),
            "apiVersion: v2\nname: mychart\nversion: 0.1.0\n",
        )
        .unwrap();
        fs::write(
            root.join("charts/app/values.yaml"),
            concat!(
                "# Café defaults — 日本語\n",
                "replicaCount: 2\n",
                "\n",
                "image:\n",
                "  repository: ghcr.io/acme/web\n",
                "  tag: \"1.4.2\"\n",
                "\n",
                "fullnameOverride: \"\"\n",
                "notes: |\n",
                "  fakeKey: should-not-be-indexed\n",
                "env:\n",
                "  - name: APP_ENV\n",
                "    value: prod\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("charts/app/templates/_helpers.tpl"),
            concat!(
                "{{- define \"mychart.fullname\" -}}\n",
                "{{- if .Values.fullnameOverride }}\n",
                "{{- .Values.fullnameOverride | trunc 63 }}\n",
                "{{- else }}\n",
                "{{- .Release.Name }}\n",
                "{{- end }}\n",
                "{{- end }}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("charts/app/templates/deployment.yaml"),
            concat!(
                "apiVersion: apps/v1\n",
                "kind: Deployment\n",
                "metadata:\n",
                "  name: {{ include \"mychart.fullname\" . }}\n",
                "spec:\n",
                "  replicas: {{ .Values.replicaCount }}\n",
                "  template:\n",
                "    spec:\n",
                "      containers:\n",
                "        - name: café\n",
                "          image: \"{{ .Values.image.repository }}:{{ $.Values.image.tag }}\"\n",
                "          pullPolicy: {{ .Values.image.pullPolicy }}\n",
                "          {{- /* {{ .Values.replicaCount }} */}}\n",
            ),
        )
        .unwrap();
        // Plain non-Helm YAML outside any chart must NOT enter the symbol graph.
        fs::write(
            root.join("config/plain.yaml"),
            "image:\n  repository: plain-should-not-index\nreplicaCount: 99\n",
        )
        .unwrap();

        let ws = test_workspace(root);
        let index = Index::open(&ws).unwrap();

        // Plain YAML has zero definitions in the index.
        assert!(
            !index.by_file.contains_key("config/plain.yaml"),
            "plain non-Helm YAML must not bloat the symbol index"
        );
        // Block scalar interior and list items must not produce fake value definitions.
        assert!(index.select("values.fakeKey").is_err());
        assert!(index.select("values.env.name").is_err());

        // Exact line spans in values.yaml and _helpers.tpl.
        let img_id = index.select("values.image").unwrap();
        assert_eq!(index.definitions[img_id].location.start, 4);
        assert_eq!(index.definitions[img_id].location.end, 6);
        let repo_id = index.select("values.image.repository").unwrap();
        assert_eq!(index.definitions[repo_id].location.start, 5);
        assert_eq!(index.definitions[repo_id].location.end, 5);
        let helper_id = index.select("mychart.fullname").unwrap();
        assert_eq!(index.definitions[helper_id].location.start, 1);
        assert_eq!(index.definitions[helper_id].location.end, 7);
        let override_id = index.select("values.fullnameOverride").unwrap();
        let deploy_id = index
            .select("charts/app/templates/deployment.yaml")
            .unwrap();

        // Direct edges: deployment.yaml -> values.image.repository (exact),
        // values.image (fallback for .Values.image.pullPolicy), and mychart.fullname (Call).
        assert!(index.incoming(repo_id).any(|e| {
            e.from == Some(deploy_id)
                && e.kind == Kind::Reference
                && e.location.file == "charts/app/templates/deployment.yaml"
                && e.location.start == 11
                && !e.inferred
        }));
        assert!(index.incoming(img_id).any(|e| {
            e.from == Some(deploy_id)
                && e.kind == Kind::Reference
                && e.location.start == 12
                && e.inferred
        }));
        assert!(index.incoming(helper_id).any(|e| {
            e.from == Some(deploy_id)
                && e.kind == Kind::Call
                && e.location.start == 4
                && !e.inferred
        }));
        // Helper links transitively to values.fullnameOverride; comment on L13 is ignored.
        assert!(index.incoming(override_id).any(|e| {
            e.from == Some(helper_id) && e.kind == Kind::Reference && e.location.start == 2
        }));
        let replicas_id = index.select("values.replicaCount").unwrap();
        let replica_lines: Vec<usize> = index
            .incoming(replicas_id)
            .map(|e| e.location.start)
            .collect();
        assert_eq!(replica_lines, vec![6]);
        // Transitive graph path connects values.fullnameOverride -> deployment.yaml via helper.
        assert!(index.path(override_id, deploy_id).is_some());
    }

    #[test]
    fn terraform_cross_file_refs_resolve_per_module_with_interpolations_and_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("envs/prod")).unwrap();
        fs::create_dir_all(root.join("envs/dev")).unwrap();

        // Two independent modules sharing identical symbol names (`var.region`, etc.)
        // verify module-directory scoping prevents cross-module ambiguity.
        for env in ["prod", "dev"] {
            let base = root.join(format!("envs/{env}"));
            fs::write(
                base.join("variables.tf"),
                concat!(
                    "variable \"region\" {\n",
                    "  type    = string\n",
                    "  default = \"eu-west-1\"\n",
                    "}\n",
                    "variable \"prefix\" {\n",
                    "  type    = string\n",
                    "  default = \"café\"\n",
                    "}\n",
                ),
            )
            .unwrap();
            fs::write(
                base.join("main.tf"),
                concat!(
                    "locals {\n",
                    "  bucket_name = \"café-${var.prefix}-${var.region}-日本語\"\n",
                    "}\n",
                    "data \"aws_ami\" \"ubuntu\" {\n",
                    "  most_recent = true\n",
                    "}\n",
                    "module \"vpc\" {\n",
                    "  source = \"terraform-aws-modules/vpc/aws\"\n",
                    "  region = var.region\n",
                    "}\n",
                    "resource \"aws_s3_bucket\" \"logs\" {\n",
                    "  bucket = local.bucket_name\n",
                    "  tags   = { note = \"über-${data.aws_ami.ubuntu.id}\" }\n",
                    "}\n",
                    "resource \"aws_s3_bucket_versioning\" \"logs\" {\n",
                    "  bucket     = aws_s3_bucket.logs.id\n",
                    "  depends_on = [aws_s3_bucket.logs, module.vpc]\n",
                    "}\n",
                ),
            )
            .unwrap();
            fs::write(
                base.join("outputs.tf"),
                concat!(
                    "output \"summary\" {\n",
                    "  value      = \"${aws_s3_bucket.logs.arn}:${data.aws_ami.ubuntu.id}:${var.region}\"\n",
                    "  depends_on = [aws_s3_bucket.logs]\n",
                    "}\n",
                    "output \"subnets\" {\n",
                    "  value = module.vpc.subnet_ids\n",
                    "}\n",
                    "output \"bucket_label\" {\n",
                    "  value = local.bucket_name\n",
                    "}\n",
                ),
            )
            .unwrap();
        }

        let ws = test_workspace(root);
        let index = Index::open(&ws).unwrap();

        for env in ["prod", "dev"] {
            let var_region = index
                .select(&format!("envs/{env}/variables.tf::var.region"))
                .unwrap();
            let var_prefix = index
                .select(&format!("envs/{env}/variables.tf::var.prefix"))
                .unwrap();
            let local_bucket = index
                .select(&format!("envs/{env}/main.tf::local.bucket_name"))
                .unwrap();
            let mod_vpc = index
                .select(&format!("envs/{env}/main.tf::module.vpc"))
                .unwrap();
            let data_ami = index
                .select(&format!("envs/{env}/main.tf::data.aws_ami.ubuntu"))
                .unwrap();
            let res_logs = index
                .select(&format!("envs/{env}/main.tf::aws_s3_bucket.logs"))
                .unwrap();
            let out_summary = index
                .select(&format!("envs/{env}/outputs.tf::output.summary"))
                .unwrap();
            let out_subnets = index
                .select(&format!("envs/{env}/outputs.tf::output.subnets"))
                .unwrap();
            let out_label = index
                .select(&format!("envs/{env}/outputs.tf::output.bucket_label"))
                .unwrap();

            // Interpolations + UTF-8 strings + depends_on resolve strictly within this module.
            assert!(
                index
                    .incoming(var_prefix)
                    .any(|e| e.from == Some(local_bucket)),
                "{env}: missing var.prefix -> local.bucket_name"
            );
            assert!(
                index
                    .incoming(var_region)
                    .any(|e| e.from == Some(local_bucket))
                    && index
                        .incoming(var_region)
                        .any(|e| e.from == Some(out_summary)),
                "{env}: missing var.region cross-file edges"
            );
            assert!(
                index
                    .incoming(local_bucket)
                    .any(|e| e.from == Some(out_label)),
                "{env}: missing local.bucket_name -> outputs.tf"
            );
            assert!(
                index.incoming(mod_vpc).any(|e| e.from == Some(out_subnets)),
                "{env}: missing module.vpc -> outputs.tf"
            );
            assert!(
                index
                    .incoming(data_ami)
                    .any(|e| e.from == Some(out_summary))
                    && index.incoming(data_ami).any(|e| e.from == Some(res_logs)),
                "{env}: missing data.aws_ami.ubuntu edges"
            );
            assert!(
                index
                    .incoming(res_logs)
                    .any(|e| e.from == Some(out_summary) && e.location.start == 2)
                    && index
                        .incoming(res_logs)
                        .any(|e| e.from == Some(out_summary) && e.location.start == 3),
                "{env}: missing aws_s3_bucket.logs interpolation + depends_on edges"
            );
            // Zero cross-module leakage from the sibling environment.
            let other = if env == "prod" { "dev" } else { "prod" };
            assert!(
                index
                    .incoming(var_region)
                    .all(|e| !e.location.file.starts_with(&format!("envs/{other}/"))),
                "{env}: leaked reference from sibling module {other}"
            );
        }
    }

    #[test]
    fn binary_cache_round_trips_helm_and_hcl_definitions_and_edges_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("chart/templates")).unwrap();
        fs::create_dir_all(root.join("infra")).unwrap();

        fs::write(
            root.join("chart/Chart.yaml"),
            "apiVersion: v2\nname: web\nversion: 1.0.0\n",
        )
        .unwrap();
        fs::write(
            root.join("chart/values.yaml"),
            "image:\n  repository: nginx\n  tag: \"1.27\"\n",
        )
        .unwrap();
        fs::write(
            root.join("chart/templates/_helpers.tpl"),
            "{{- define \"web.name\" -}}web{{- end -}}\n",
        )
        .unwrap();
        fs::write(
            root.join("chart/templates/deploy.yaml"),
            "name: {{ include \"web.name\" . }}\nimage: {{ .Values.image.repository }}\n",
        )
        .unwrap();
        fs::write(root.join("infra/variables.tf"), "variable \"region\" {}\n").unwrap();
        fs::write(
            root.join("infra/main.tf"),
            "resource \"aws_s3_bucket\" \"logs\" {\n  bucket = \"${var.region}-logs\"\n}\n",
        )
        .unwrap();

        let ws = test_workspace(root);
        let fresh = Index::open(&ws).unwrap();
        assert!(fresh.refresh.parsed >= 5);
        let bin_path = ws.state.join("index.bin");
        let saved_bytes = fs::read(&bin_path).unwrap();
        let sections = binary::split_sections(&saved_bytes).unwrap();
        assert_eq!(sections.version, VERSION);

        // Warm fast-path open from `.justless/index.bin` matches fresh build losslessly.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(warm.refresh.reused, fresh.refresh.parsed);

        let snap_defs = |idx: &Index| -> Vec<_> {
            idx.definitions
                .iter()
                .map(|d| {
                    (
                        d.qualified.clone(),
                        d.kind.clone(),
                        d.location.clone(),
                        d.declaration,
                        d.test,
                    )
                })
                .collect()
        };
        let snap_edges = |idx: &Index| -> Vec<_> {
            idx.edges
                .iter()
                .map(|e| (e.from, e.to, e.kind, e.location.clone(), e.inferred))
                .collect()
        };
        assert_eq!(snap_defs(&warm), snap_defs(&fresh));
        assert_eq!(snap_edges(&warm), snap_edges(&fresh));
        assert_eq!(warm.by_name, fresh.by_name);

        // Raw-section decode + re-assembly via `with_removed` also preserves all Helm & HCL facts.
        let (rebuilt, _) = warm.with_removed(&[], &[]).unwrap();
        assert_eq!(snap_defs(&rebuilt), snap_defs(&fresh));
        assert_eq!(snap_edges(&rebuilt), snap_edges(&fresh));
        assert!(rebuilt.select("values.image.repository").is_ok());
        assert!(rebuilt.select("web.name").is_ok());
        assert!(rebuilt.select("var.region").is_ok());
        assert!(rebuilt.select("aws_s3_bucket.logs").is_ok());
    }

    #[test]
    fn corrupt_helm_and_foreign_ref_owners_are_rejected_and_guarded() {
        let mut helm_cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        helm_cache.files.insert(
            "chart/values.yaml".into(),
            Parsed {
                digest: "d1".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: Some(polyglot::parse_helm(
                    "chart".into(),
                    polyglot::HelmRole::Values,
                    "replicaCount: 2\n",
                )),
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        helm_cache.files.insert(
            "chart/templates/deploy.yaml".into(),
            Parsed {
                digest: "d2".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: Some(polyglot::HelmFacts {
                    chart_root: "chart".into(),
                    lines: 1,
                    definitions: Vec::new(),
                    references: vec![polyglot::Reference {
                        qualifier: None,
                        target: None,
                        name: "values.replicaCount".into(),
                        from: Some(9999),
                        line: 1,
                        kind: Kind::Reference,
                    }],
                }),
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );

        // Corrupt JSON/in-memory cache must never panic `Index::assemble`.
        let (assembled, _) = Index::assemble(
            &helm_cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(
            assembled.edges.is_empty(),
            "out-of-bounds helm ref owner must be skipped"
        );
        // Corrupt binary cache must be cleanly rejected during decode.
        let encoded = binary::encode(&helm_cache, &BTreeMap::new(), &assembled);
        let sections = binary::split_sections(&encoded).unwrap();
        let err = binary::decode_raw_cache(sections.raw)
            .err()
            .expect("corrupt helm cache must be rejected");
        assert!(
            err.to_string().contains("invalid helm reference owner"),
            "unexpected error: {err:#}"
        );

        // Same bounds check for foreign `from` owners.
        let mut foreign_ref_cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        foreign_ref_cache.files.insert(
            "app.py".into(),
            Parsed {
                digest: "f1".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: Some(polyglot::Facts {
                    import_ranges: Vec::new(),
                    grammar: Grammar::Python,
                    lines: 2,
                    definitions: vec![polyglot::Definition {
                        bytes: 0..0,
                        signature_start: 0,
                        header_end: 0,
                        name: "target".into(),
                        kind: "function".into(),
                        path: "target".into(),
                        start: 1,
                        end: 1,
                        declaration: 1,
                        test: false,
                    }],
                    references: vec![polyglot::Reference {
                        qualifier: None,
                        target: None,
                        name: "target".into(),
                        from: Some(9999),
                        line: 2,
                        kind: Kind::Call,
                    }],
                    imports: Vec::new(),
                    routes: Vec::new(),
                }),
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled_ref, _) = Index::assemble(
            &foreign_ref_cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(assembled_ref.edges.is_empty());
        let enc_ref = binary::encode(&foreign_ref_cache, &BTreeMap::new(), &assembled_ref);
        let sec_ref = binary::split_sections(&enc_ref).unwrap();
        let err_ref = binary::decode_raw_cache(sec_ref.raw)
            .err()
            .expect("corrupt foreign reference cache must be rejected");
        assert!(
            err_ref
                .to_string()
                .contains("invalid foreign reference owner"),
            "unexpected error: {err_ref:#}"
        );

        // Same bounds check for foreign route `handler` indices.
        let mut foreign_route_cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        foreign_route_cache.files.insert(
            "routes.py".into(),
            Parsed {
                digest: "r1".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: Some(polyglot::Facts {
                    import_ranges: Vec::new(),
                    grammar: Grammar::Python,
                    lines: 2,
                    definitions: Vec::new(),
                    references: vec![polyglot::Reference {
                        qualifier: None,
                        target: None,
                        name: "/boom".into(),
                        from: None,
                        line: 2,
                        kind: Kind::Route,
                    }],
                    imports: Vec::new(),
                    routes: vec![polyglot::Route {
                        method: Some(HttpMethod::Get),
                        path: "/boom".into(),
                        handler: 9999,
                    }],
                }),
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled_route, _) = Index::assemble(
            &foreign_route_cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(assembled_route.edges.is_empty());
        assert!(!assembled_route.by_name.contains_key("/boom"));
        let enc_route = binary::encode(&foreign_route_cache, &BTreeMap::new(), &assembled_route);
        let sec_route = binary::split_sections(&enc_route).unwrap();
        let err_route = binary::decode_raw_cache(sec_route.raw)
            .err()
            .expect("corrupt foreign route cache must be rejected");
        assert!(
            err_route
                .to_string()
                .contains("invalid foreign route handler"),
            "unexpected error: {err_route:#}"
        );
    }

    #[test]
    fn oversized_and_binary_chart_yaml_keep_warm_and_cold_cache_coherent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("charts/big/templates")).unwrap();
        fs::create_dir_all(root.join("charts/bin/templates")).unwrap();
        fs::write(root.join(".justless.toml"), "max_file_bytes = 64\n").unwrap();

        // Oversized Chart.yaml (> 64 bytes) and binary NUL-byte Chart.yaml.
        fs::write(
            root.join("charts/big/Chart.yaml"),
            format!(
                "apiVersion: v2\nname: big\ndescription: {}\n",
                "x".repeat(80)
            ),
        )
        .unwrap();
        fs::write(root.join("charts/big/values.yaml"), "replicaCount: 2\n").unwrap();
        fs::write(
            root.join("charts/big/templates/deploy.yaml"),
            "replicas: {{ .Values.replicaCount }}\n",
        )
        .unwrap();

        fs::write(
            root.join("charts/bin/Chart.yaml"),
            b"apiVersion: v2\0name: bin\n",
        )
        .unwrap();
        fs::write(root.join("charts/bin/values.yaml"), "binVal: 1\n").unwrap();
        fs::write(
            root.join("charts/bin/templates/deploy.yaml"),
            "val: {{ .Values.binVal }}\n",
        )
        .unwrap();

        let ws = test_workspace(root);
        let cold = Index::open(&ws).unwrap();
        assert!(cold.select("values.replicaCount").is_err());
        assert!(cold.select("values.binVal").is_err());

        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert!(warm.select("values.replicaCount").is_err());
        assert!(warm.select("values.binVal").is_err());

        // Removing ineligible manifests preserves warm == cold parity.
        fs::remove_file(root.join("charts/big/Chart.yaml")).unwrap();
        fs::remove_file(root.join("charts/bin/Chart.yaml")).unwrap();
        let after_remove = Index::open(&ws).unwrap();
        assert!(after_remove.select("values.replicaCount").is_err());
        assert!(after_remove.select("values.binVal").is_err());

        // Writing valid eligible Chart.yaml files activates both charts cleanly.
        fs::write(
            root.join("charts/big/Chart.yaml"),
            "apiVersion: v2\nname: big\n",
        )
        .unwrap();
        fs::write(
            root.join("charts/bin/Chart.yaml"),
            "apiVersion: v2\nname: bin\n",
        )
        .unwrap();
        let active = Index::open(&ws).unwrap();
        let rep_id = active.select("values.replicaCount").unwrap();
        let bin_id = active.select("values.binVal").unwrap();
        assert!(active.incoming(rep_id).next().is_some());
        assert!(active.incoming(bin_id).next().is_some());

        // Warm open matches active cold build, and making Chart.yaml oversized again deactivates it.
        let active_warm = Index::open(&ws).unwrap();
        assert_eq!(active_warm.refresh.parsed, 0);
        assert!(active_warm.select("values.replicaCount").is_ok());

        fs::write(
            root.join("charts/big/Chart.yaml"),
            format!(
                "apiVersion: v2\nname: big\ndescription: {}\n",
                "y".repeat(80)
            ),
        )
        .unwrap();
        let deactivated = Index::open(&ws).unwrap();
        assert!(deactivated.select("values.replicaCount").is_err());
        assert!(deactivated.select("values.binVal").is_ok());
    }

    #[test]
    fn hcl_import_target_resolves_relative_modules_with_windows_separators() {
        let empty = polyglot::Facts {
            import_ranges: Vec::new(),
            grammar: Grammar::Hcl,
            lines: 1,
            definitions: Vec::new(),
            references: Vec::new(),
            imports: Vec::new(),
            routes: Vec::new(),
        };
        let files = [
            "envs\\prod\\main.tf",
            "modules\\vpc\\main.tf",
            "envs/prod/modules/vpc/main.tf",
            "shared\\network.tf",
        ];
        let mut units = BTreeMap::new();
        for (idx, file) in files.iter().enumerate() {
            units.insert(*file, (idx, idx, &empty));
        }
        let mut by_family = BTreeMap::new();
        by_family.insert(Grammar::Hcl, files.to_vec());
        let configs = ProjectConfigs::default();

        assert_eq!(
            import_target(
                "envs\\prod\\main.tf",
                Grammar::Hcl,
                "../../modules/vpc",
                &configs,
                &units,
                &by_family
            ),
            Some("modules\\vpc\\main.tf")
        );
        assert_eq!(
            import_target(
                "envs/prod/main.tf",
                Grammar::Hcl,
                "../../modules/vpc",
                &configs,
                &units,
                &by_family
            ),
            Some("modules\\vpc\\main.tf")
        );
        assert_eq!(
            import_target(
                "envs\\prod\\main.tf",
                Grammar::Hcl,
                "./modules/vpc",
                &configs,
                &units,
                &by_family
            ),
            Some("envs/prod/modules/vpc/main.tf")
        );
        assert_eq!(
            import_target(
                "envs\\main.tf",
                Grammar::Hcl,
                "../shared",
                &configs,
                &units,
                &by_family
            ),
            Some("shared\\network.tf")
        );
        assert_eq!(
            import_target(
                "envs\\main.tf",
                Grammar::Hcl,
                "../../../outside",
                &configs,
                &units,
                &by_family
            ),
            None
        );
    }
}

#[cfg(test)]
mod rust_receiver_tests {
    use super::*;

    fn canonical_workspace(root: &Path) -> Workspace {
        let root = root.canonicalize().unwrap();
        Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root,
        }
    }

    fn method_edges_from(index: &Index, caller: &str) -> Vec<(String, usize, bool)> {
        let from_id = index.select(caller).unwrap();
        index
            .outgoing(from_id)
            .filter(|edge| edge.kind == Kind::Method)
            .map(|edge| {
                (
                    index.definitions[edge.to].qualified.clone(),
                    edge.location.start,
                    edge.inferred,
                )
            })
            .collect()
    }

    #[test]
    fn resolves_constructors_chains_fields_patterns_aliases_and_reexports_as_certain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("core_pkg/src")).unwrap();
        fs::create_dir_all(root.join("mid_pkg/src")).unwrap();
        fs::create_dir_all(root.join("app_pkg/src")).unwrap();

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core_pkg\", \"mid_pkg\", \"app_pkg\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("core_pkg/Cargo.toml"),
            "[package]\nname = \"core_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("core_pkg/src/lib.rs"),
            concat!(
                "#[derive(Clone, Default)]\n",
                "pub struct Owner {\n",
                "    pub helper: Helper,\n",
                "    pub opt: Option<Helper>,\n",
                "}\n",
                "pub struct Helper;\n",
                "pub struct Builder;\n",
                "pub struct Wrapper(pub Owner);\n",
                "pub enum Status { Open, Closed }\n",
                "pub type OwnerAlias = Owner;\n",
                "pub type OwnerResult = Result<Owner, ()>;\n",
                "pub type SharedOwner = std::sync::Arc<Owner>;\n",
                "pub const DEFAULT_OWNER: Owner = Owner { helper: Helper, opt: None };\n",
                "\n",
                "impl Helper {\n",
                "    pub fn run(&self) {}\n",
                "}\n",
                "impl Builder {\n",
                "    pub fn step(self) -> Self { self }\n",
                "    pub fn build(self) -> Owner { Owner::new() }\n",
                "}\n",
                "impl Status {\n",
                "    pub fn is_open(&self) -> bool { true }\n",
                "}\n",
                "impl From<u32> for Owner {\n",
                "    fn from(_: u32) -> Self { Self::new() }\n",
                "}\n",
                "impl From<&str> for Owner {\n",
                "    fn from(_: &str) -> Self { Self::new() }\n",
                "}\n",
                "impl Owner {\n",
                "    pub fn new() -> Self { Self { helper: Helper, opt: None } }\n",
                "    pub fn open() -> Result<Self, ()> { Ok(Self::new()) }\n",
                "    pub fn parse() -> Option<Self> { Some(Self::new()) }\n",
                "    pub async fn load() -> Result<Self, ()> { Ok(Self::new()) }\n",
                "    pub fn builder() -> Builder { Builder }\n",
                "    pub fn run(&self) {}\n",
                "    pub fn unique_launch(&self) {}\n",
                "    pub fn call_fields(&self) -> Option<()> {\n",
                "        self.helper.run();\n",
                "        self.opt.as_ref()?.run();\n",
                "        if let Some(h) = &self.opt {\n",
                "            h.run();\n",
                "        }\n",
                "        Some(())\n",
                "    }\n",
                "}\n",
                "impl Wrapper {\n",
                "    pub fn forward(&self) {\n",
                "        self.0.run();\n",
                "    }\n",
                "}\n",
                "pub fn make_owner() -> Owner { Owner::new() }\n",
                "pub fn try_make_owner() -> Result<Owner, ()> { Ok(Owner::new()) }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("mid_pkg/Cargo.toml"),
            concat!(
                "[package]\nname = \"mid_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\ncore_pkg = { path = \"../core_pkg\" }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("mid_pkg/src/lib.rs"),
            "pub mod reexport {\n    pub use core_pkg::Owner;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("app_pkg/Cargo.toml"),
            concat!(
                "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\n",
                "core_pkg = { path = \"../core_pkg\" }\n",
                "mid_pkg = { path = \"../mid_pkg\" }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("app_pkg/src/lib.rs"),
            concat!(
                "use core_pkg::{DEFAULT_OWNER, Owner, OwnerAlias, OwnerResult, SharedOwner, Status, Wrapper};\n",
                "pub fn constructors() -> Result<(), ()> {\n",
                "    let a = Owner::new();\n",
                "    a.run();\n",
                "    let b = Owner::open()?;\n",
                "    b.run();\n",
                "    let c = Owner::parse().unwrap();\n",
                "    c.run();\n",
                "    let d = Owner::open().expect(\"ok\");\n",
                "    d.run();\n",
                "    let e = Owner::open().context(\"ctx\")?;\n",
                "    e.run();\n",
                "    let f = Owner::parse().unwrap_or_default();\n",
                "    f.run();\n",
                "    let g = Owner::default();\n",
                "    g.run();\n",
                "    let h = Owner::from(1u32);\n",
                "    h.run();\n",
                "    let i = Owner::try_from(\"x\")?;\n",
                "    i.run();\n",
                "    let j = Owner::new().clone();\n",
                "    j.run();\n",
                "    Ok(())\n",
                "}\n",
                "pub fn ok_unwrap() -> Option<()> {\n",
                "    let x = Owner::open().ok()?;\n",
                "    x.run();\n",
                "    Some(())\n",
                "}\n",
                "pub async fn async_ctor() -> Result<(), ()> {\n",
                "    let a = Owner::load().await?;\n",
                "    a.run();\n",
                "    Ok(())\n",
                "}\n",
                "pub fn free_fns_without_importing_return_type() -> Result<(), ()> {\n",
                "    let a = core_pkg::make_owner();\n",
                "    a.run();\n",
                "    let b = core_pkg::try_make_owner()?;\n",
                "    b.run();\n",
                "    Ok(())\n",
                "}\n",
                "pub fn chains_and_values() {\n",
                "    Owner::builder().step().build().run();\n",
                "    Wrapper(Owner::new()).forward();\n",
                "    let s = Status::Open;\n",
                "    let _ = s.is_open();\n",
                "    DEFAULT_OWNER.run();\n",
                "    mid_pkg::reexport::Owner::new().run();\n",
                "}\n",
                "pub fn patterns() -> Option<()> {\n",
                "    let Some(a) = Owner::parse() else { return None };\n",
                "    a.run();\n",
                "    if let Ok(b) = Owner::open() {\n",
                "        b.run();\n",
                "    }\n",
                "    match Owner::open() {\n",
                "        Ok(c) => c.run(),\n",
                "        Err(_) => {}\n",
                "    }\n",
                "    let d = match Owner::open() {\n",
                "        Ok(v) => v,\n",
                "        Err(_) => return None,\n",
                "    };\n",
                "    d.run();\n",
                "    Some(())\n",
                "}\n",
                "pub fn aliases(a: &OwnerAlias, r: OwnerResult, s: &SharedOwner) {\n",
                "    a.run();\n",
                "    r.unwrap().run();\n",
                "    s.unique_launch();\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();

        // Notice `Owner::run` and `Helper::run` share the method name `run`!
        // Every call must resolve to the exact owner as certain (`inferred == false`).
        let ctor_edges = method_edges_from(&index, "app_pkg::constructors");
        let owner_run_lines: Vec<usize> = ctor_edges
            .iter()
            .filter(|(to, _, inf)| to == "core_pkg::Owner::run" && !*inf)
            .map(|(_, line, _)| *line)
            .collect();
        assert_eq!(
            owner_run_lines,
            vec![4, 6, 8, 10, 12, 14, 16, 18, 20, 22],
            "expected all 10 constructor patterns to resolve as certain: {ctor_edges:?}"
        );

        let ok_edges = method_edges_from(&index, "app_pkg::ok_unwrap");
        assert!(
            ok_edges.contains(&("core_pkg::Owner::run".into(), 27, false)),
            "{ok_edges:?}"
        );

        let async_edges = method_edges_from(&index, "app_pkg::async_ctor");
        assert!(
            async_edges.contains(&("core_pkg::Owner::run".into(), 32, false)),
            "{async_edges:?}"
        );

        let free_edges =
            method_edges_from(&index, "app_pkg::free_fns_without_importing_return_type");
        assert!(
            free_edges.contains(&("core_pkg::Owner::run".into(), 37, false))
                && free_edges.contains(&("core_pkg::Owner::run".into(), 39, false)),
            "{free_edges:?}"
        );

        let chain_edges = method_edges_from(&index, "app_pkg::chains_and_values");
        for expected in [
            ("core_pkg::Builder::step", 43, false),
            ("core_pkg::Builder::build", 43, false),
            ("core_pkg::Owner::run", 43, false),
            ("core_pkg::Wrapper::forward", 44, false),
            ("core_pkg::Status::is_open", 46, false),
            ("core_pkg::Owner::run", 47, false),
            ("core_pkg::Owner::run", 48, false),
        ] {
            assert!(
                chain_edges.contains(&(expected.0.into(), expected.1, expected.2)),
                "missing {expected:?} in {chain_edges:?}"
            );
        }

        let pat_edges = method_edges_from(&index, "app_pkg::patterns");
        let pat_lines: Vec<usize> = pat_edges
            .iter()
            .filter(|(to, _, inf)| to == "core_pkg::Owner::run" && !*inf)
            .map(|(_, line, _)| *line)
            .collect();
        assert_eq!(pat_lines, vec![52, 54, 57, 64], "{pat_edges:?}");

        let field_edges = method_edges_from(&index, "core_pkg::Owner::call_fields");
        let helper_lines: Vec<usize> = field_edges
            .iter()
            .filter(|(to, _, inf)| to == "core_pkg::Helper::run" && !*inf)
            .map(|(_, line, _)| *line)
            .collect();
        assert_eq!(helper_lines, vec![40, 41, 43], "{field_edges:?}");

        let tuple_edges = method_edges_from(&index, "core_pkg::Wrapper::forward");
        assert!(
            tuple_edges.contains(&("core_pkg::Owner::run".into(), 50, false)),
            "{tuple_edges:?}"
        );

        let alias_edges = method_edges_from(&index, "app_pkg::aliases");
        assert!(
            alias_edges.contains(&("core_pkg::Owner::run".into(), 68, false))
                && alias_edges.contains(&("core_pkg::Owner::run".into(), 69, false))
                && alias_edges.contains(&("core_pkg::Owner::unique_launch".into(), 70, false)),
            "{alias_edges:?}"
        );

        // Warm reopen from `.justless/index.bin` matches cold open identically.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(
            method_edges_from(&warm, "app_pkg::constructors"),
            ctor_edges
        );
        assert_eq!(
            method_edges_from(&warm, "app_pkg::chains_and_values"),
            chain_edges
        );
    }

    #[test]
    fn negative_cases_produce_zero_false_positive_certain_method_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"neg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub struct Owner;\n",
                "pub struct Other;\n",
                "pub struct T;\n",
                "pub struct Boxed<T>(pub T);\n",
                "impl Owner {\n",
                "    pub fn new() -> Self { Owner }\n",
                "    pub fn open() -> Result<Self, ()> { Ok(Owner) }\n",
                "    pub fn parse() -> Option<Self> { Some(Owner) }\n",
                "    pub async fn load() -> Result<Self, ()> { Ok(Owner) }\n",
                "    pub fn into_other() -> Other { Other }\n",
                "    pub fn count() -> usize { 1 }\n",
                "    pub fn run(&self) {}\n",
                "    pub fn solo(&self) {}\n",
                "}\n",
                "impl Other {\n",
                "    pub fn new() -> Self { Other }\n",
                "    pub fn run(&self) {}\n",
                "}\n",
                "impl T {\n",
                "    pub fn run(&self) {}\n",
                "}\n",
                "impl<T> Boxed<T> {\n",
                "    pub fn get_inner(&self) -> &T { &self.0 }\n",
                "}\n",
                "pub fn make_owner() -> Owner { Owner }\n",
                "pub fn check_all(b: &Boxed<u32>) {\n",
                "    let o = Owner::into_other();\n",
                "    o.run();\n",
                "    let n = Owner::count();\n",
                "    n.solo();\n",
                "    let res = Owner::open();\n",
                "    res.solo();\n",
                "    let fut = Owner::load();\n",
                "    fut.solo();\n",
                "    let err = Owner::open().unwrap_err();\n",
                "    err.run();\n",
                "    let mapped = Owner::parse().map(|_| 1u32);\n",
                "    mapped.unwrap().run();\n",
                "    b.get_inner().run();\n",
                "    let make_owner = || Other;\n",
                "    let shadowed = make_owner();\n",
                "    shadowed.run();\n",
                "    let fn_item = make_owner;\n",
                "    fn_item.run();\n",
                "    let a = Owner::new();\n",
                "    let from_block = {\n",
                "        let a = Other::new();\n",
                "        a\n",
                "    };\n",
                "    from_block.run();\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();
        let edges = method_edges_from(&index, "neg::check_all");

        // `Owner::into_other()` MUST resolve to `Other::run` (certain), never `Owner::run`.
        assert!(
            edges.contains(&("neg::Other::run".into(), 28, false)),
            "expected Other::run on line 28: {edges:?}"
        );
        // None of the negative calls may produce ANY link to `Owner::run`, `Owner::solo`, or `T::run`!
        let bad: Vec<_> = edges
            .iter()
            .filter(|(to, _, _)| {
                matches!(
                    to.as_str(),
                    "neg::Owner::run" | "neg::Owner::solo" | "neg::T::run"
                )
            })
            .collect();
        assert!(
            bad.is_empty(),
            "unexpected false-positive method links: {bad:?} (all: {edges:?})"
        );
    }

    #[test]
    fn resolves_enum_variants_struct_patterns_result_err_and_pattern_scoping_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("types_pkg/src")).unwrap();
        fs::create_dir_all(root.join("app_pkg/src")).unwrap();

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"types_pkg\", \"app_pkg\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("types_pkg/Cargo.toml"),
            "[package]\nname = \"types_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("types_pkg/src/lib.rs"),
            concat!(
                "pub struct BazelScan;\n",
                "pub struct MinitestScan;\n",
                "pub struct OrderClient;\n",
                "pub struct Store;\n",
                "pub struct Good;\n",
                "pub struct MyErr;\n",
                "impl BazelScan { pub fn observe(&mut self) {} }\n",
                "impl MinitestScan { pub fn observe(&mut self) {} }\n",
                "impl OrderClient { pub fn observe(&self) {} }\n",
                "impl Store { pub fn observe(&self) {} }\n",
                "impl Good { pub fn observe(&self) {} }\n",
                "impl MyErr { pub fn observe(&self) {} }\n",
                "pub struct Cfg { pub store: Store }\n",
                "pub struct WrapStore(pub Store);\n",
                "pub enum RemoteMsg {\n",
                "    Bazel(Box<BazelScan>),\n",
                "    Order { client: OrderClient },\n",
                "}\n",
                "pub fn try_unit() -> Result<(), MyErr> { Err(MyErr) }\n",
                "pub fn try_good() -> Result<Good, MyErr> { Ok(Good) }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("app_pkg/Cargo.toml"),
            concat!(
                "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\ntypes_pkg = { path = \"../types_pkg\" }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("app_pkg/src/lib.rs"),
            concat!(
                "use types_pkg::{BazelScan, Cfg, Good, MinitestScan, MyErr, OrderClient, RemoteMsg, Store, WrapStore};\n",
                "pub type RemoteAlias = RemoteMsg;\n",
                "pub enum LocalScan { Bazel(Box<BazelScan>), Minitest(MinitestScan) }\n",
                "pub struct Runner { inner: LocalScan }\n",
                "impl Runner {\n",
                "    pub fn dispatch(&mut self) {\n",
                "        match &mut self.inner {\n",
                "            LocalScan::Bazel(s) => s.observe(),\n",
                "            LocalScan::Minitest(s) => s.observe(),\n",
                "        }\n",
                "    }\n",
                "}\n",
                "pub fn cross_crate_patterns(m: RemoteMsg, alias: RemoteAlias, cfg: Cfg, ws: WrapStore) {\n",
                "    match m {\n",
                "        RemoteMsg::Bazel(mut s) => s.observe(),\n",
                "        RemoteMsg::Order { client } => client.observe(),\n",
                "    }\n",
                "    if let RemoteAlias::Bazel(mut s) = alias {\n",
                "        s.observe();\n",
                "    }\n",
                "    let Cfg { store } = cfg;\n",
                "    store.observe();\n",
                "    let WrapStore(s) = ws;\n",
                "    s.observe();\n",
                "}\n",
                "pub fn result_and_option_patterns(res: Result<Good, MyErr>, slice: &[Store]) {\n",
                "    if let Ok(g) = res.as_ref() { g.observe(); }\n",
                "    if let Err(e) = res.as_ref() { e.observe(); }\n",
                "    if let Some(e) = res.err() { e.observe(); }\n",
                "    if let Some(g) = res.ok() { g.observe(); }\n",
                "    if let Err(e) = types_pkg::try_unit() { e.observe(); }\n",
                "    let Some(e) = types_pkg::try_unit().err() else { return; };\n",
                "    e.observe();\n",
                "    let _ = types_pkg::try_good().map_err(|e| e.observe());\n",
                "    if let [first, rest @ ..] = slice {\n",
                "        first.observe();\n",
                "        rest[0].observe();\n",
                "    }\n",
                "}\n",
                "pub enum AmbA { Item(Good) }\n",
                "pub enum AmbB { Item(MyErr) }\n",
                "pub fn soundness<T>(u: T, opt: Option<Good>, r_unit: Result<Good, ()>) {\n",
                "    match u {\n",
                "        Item(x) => x.observe(),\n",
                "        _ => {}\n",
                "    }\n",
                "    if let Err(e) = r_unit { e.observe(); }\n",
                "    if let Some(e) = r_unit.err() { e.observe(); }\n",
                "    if let Some(g) = opt {\n",
                "        g.observe();\n",
                "    }\n",
                "    let _ = types_pkg::try_unit().ok().map(|v| v.observe());\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();

        // Notice ALL 6 structs define the exact same method name `observe`!
        // Every certain (`inferred == false`) link must hit its exact owner.
        let dispatch_edges = method_edges_from(&index, "app_pkg::Runner::dispatch");
        assert!(
            dispatch_edges.contains(&("types_pkg::BazelScan::observe".into(), 8, false))
                && dispatch_edges.contains(&("types_pkg::MinitestScan::observe".into(), 9, false)),
            "expected certain BazelScan and MinitestScan calls: {dispatch_edges:?}"
        );

        let cross_edges = method_edges_from(&index, "app_pkg::cross_crate_patterns");
        for expected in [
            ("types_pkg::BazelScan::observe", 15, false),
            ("types_pkg::OrderClient::observe", 16, false),
            ("types_pkg::BazelScan::observe", 19, false),
            ("types_pkg::Store::observe", 22, false),
            ("types_pkg::Store::observe", 24, false),
        ] {
            assert!(
                cross_edges.contains(&(expected.0.into(), expected.1, expected.2)),
                "missing {expected:?} in {cross_edges:?}"
            );
        }

        let res_edges = method_edges_from(&index, "app_pkg::result_and_option_patterns");
        for expected in [
            ("types_pkg::Good::observe", 27, false),
            ("types_pkg::MyErr::observe", 28, false),
            ("types_pkg::MyErr::observe", 29, false),
            ("types_pkg::Good::observe", 30, false),
            ("types_pkg::MyErr::observe", 31, false),
            ("types_pkg::MyErr::observe", 33, false),
            ("types_pkg::MyErr::observe", 34, false),
            ("types_pkg::Store::observe", 36, false),
            ("types_pkg::Store::observe", 37, false),
        ] {
            assert!(
                res_edges.contains(&(expected.0.into(), expected.1, expected.2)),
                "missing {expected:?} in {res_edges:?}"
            );
        }

        // Soundness: only `opt` on line 50 produces a certain call (`Good::observe`);
        // ambiguous `Item(x)`, `Result<Good, ()>` error, and `Result<(), MyErr>.ok()`
        // must NEVER produce any certain call.
        let sound_edges = method_edges_from(&index, "app_pkg::soundness");
        let certain_sound: Vec<_> = sound_edges.iter().filter(|(_, _, inf)| !*inf).collect();
        assert_eq!(
            certain_sound,
            vec![&("types_pkg::Good::observe".into(), 50, false)],
            "unexpected certain links in soundness test: {sound_edges:?}"
        );

        // Warm binary cache reopen preserves every edge losslessly.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(
            method_edges_from(&warm, "app_pkg::Runner::dispatch"),
            dispatch_edges
        );
        assert_eq!(
            method_edges_from(&warm, "app_pkg::cross_crate_patterns"),
            cross_edges
        );
        assert_eq!(
            method_edges_from(&warm, "app_pkg::result_and_option_patterns"),
            res_edges
        );
    }

    #[test]
    fn corrupt_rust_receiver_cache_indices_are_rejected_on_decode() {
        let mut cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        cache.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "d1".into(),
                syntax: Syntax {
                    use_ranges: Vec::new(),
                    symbols: Vec::new(),
                    references: Vec::new(),
                    imports: Vec::new(),
                    modules: Vec::new(),
                    symbol_types: Vec::new(),
                    fields: Vec::new(),
                    receivers: vec![ReceiverChain {
                        reference: 999,
                        root: ReceiverRoot::Call(vec!["Owner".into(), "new".into()]),
                        steps: vec![ReceiverStep::Unwrap],
                    }],
                    passthroughs: Vec::new(),
                    routes: Vec::new(),
                    trait_impls: Vec::new(),
                    trait_supertraits: Vec::new(),
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let encoded = binary::encode(&cache, &BTreeMap::new(), &assembled);
        let sections = binary::split_sections(&encoded).unwrap();
        let err = binary::decode_raw_cache(sections.raw)
            .err()
            .expect("corrupt receiver chain reference index must fail decode");
        assert!(
            err.to_string().contains("invalid receiver chain reference"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn corrupt_passthrough_symbol_index_is_rejected_on_decode() {
        let mut cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        cache.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "d2".into(),
                syntax: Syntax {
                    passthroughs: vec![GenericPassthrough {
                        symbol: 99,
                        param_wrappers: vec![Wrapper::Mutex],
                        return_wrappers: vec![Wrapper::Guard],
                        is_async: false,
                    }],
                    ..Syntax::default()
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let encoded = binary::encode(&cache, &BTreeMap::new(), &assembled);
        let sections = binary::split_sections(&encoded).unwrap();
        let err = binary::decode_raw_cache(sections.raw)
            .err()
            .expect("corrupt passthrough symbol index must fail decode");
        assert!(
            err.to_string()
                .contains("invalid generic passthrough symbol"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn resolves_smart_pointers_locks_cells_guards_and_generic_passthrough_as_certain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"locks\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "use std::borrow::Cow;\n",
                "use std::cell::{Cell, OnceCell, RefCell};\n",
                "use std::mem::ManuallyDrop;\n",
                "use std::pin::Pin;\n",
                "use std::rc::Rc;\n",
                "use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};\n",
                "\n",
                "#[derive(Clone, Copy, Default)]\n",
                "pub struct Store;\n",
                "pub struct Competing;\n",
                "impl Store {\n",
                "    pub fn new() -> Self { Store }\n",
                "    pub fn update(&self) {}\n",
                "    pub fn lookup(&self) {}\n",
                "}\n",
                "impl Competing {\n",
                "    pub fn update(&self) {}\n",
                "    pub fn lookup(&self) {}\n",
                "}\n",
                "pub struct Shared {\n",
                "    pub store: Mutex<Store>,\n",
                "    pub totals: Arc<Mutex<Store>>,\n",
                "    pub rw: RwLock<Store>,\n",
                "}\n",
                "fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {\n",
                "    m.lock().unwrap_or_else(|e| e.into_inner())\n",
                "}\n",
                "static GLOBAL_LAZY: LazyLock<Store> = LazyLock::new(|| Store::new());\n",
                "static GLOBAL_ONCE: OnceLock<Store> = OnceLock::new();\n",
                "\n",
                "pub fn mutex_and_option_lock(opt: Option<&Mutex<Store>>) -> Option<()> {\n",
                "    let m = opt?;\n",
                "    m.lock().unwrap_or_else(|e| e.into_inner()).lookup();\n",
                "    if let Some(inner) = opt {\n",
                "        inner.lock().unwrap().update();\n",
                "    }\n",
                "    let built = Mutex::new(Store::default());\n",
                "    built.lock().expect(\"ok\").update();\n",
                "    let arc_m = Arc::new(Mutex::new(Store::new()));\n",
                "    let arc_m2 = Arc::clone(&arc_m);\n",
                "    arc_m2.lock().unwrap().lookup();\n",
                "    Some(())\n",
                "}\n",
                "pub fn rwlock_cells_and_deref(\n",
                "    rw: &RwLock<Store>,\n",
                "    rc_cell: Rc<RefCell<Store>>,\n",
                "    cell: &Cell<Store>,\n",
                "    once: &OnceCell<Store>,\n",
                "    boxed: Box<Store>,\n",
                "    pinned: Pin<Box<Store>>,\n",
                "    mut cow: Cow<'_, Store>,\n",
                "    md: ManuallyDrop<Store>,\n",
                ") {\n",
                "    rw.read().unwrap().lookup();\n",
                "    rw.write().unwrap().update();\n",
                "    rc_cell.borrow().lookup();\n",
                "    rc_cell.borrow_mut().update();\n",
                "    cell.get().lookup();\n",
                "    once.get_or_init(|| Store::new()).lookup();\n",
                "    if let Some(s) = once.get() {\n",
                "        s.update();\n",
                "    }\n",
                "    boxed.lookup();\n",
                "    pinned.update();\n",
                "    cow.lookup();\n",
                "    cow.to_mut().update();\n",
                "    cow.into_owned().lookup();\n",
                "    md.update();\n",
                "    GLOBAL_LAZY.lookup();\n",
                "    GLOBAL_ONCE.get_or_init(|| Store::new()).update();\n",
                "    let local_lazy = LazyLock::new(|| Store::new());\n",
                "    local_lazy.lookup();\n",
                "}\n",
                "pub fn passthrough_calls(shared: &Arc<Shared>) {\n",
                "    lock(&shared.store).update();\n",
                "    lock(&shared.totals).lookup();\n",
                "    let guard = lock(&shared.store);\n",
                "    guard.lookup();\n",
                "    shared.rw.read().unwrap().lookup();\n",
                "}\n",
                "pub mod pl {\n",
                "    use super::Store;\n",
                "    use parking_lot::Mutex;\n",
                "    pub fn direct_lock(m: &Mutex<Store>) {\n",
                "        m.lock().update();\n",
                "    }\n",
                "}\n",
                "pub mod tk {\n",
                "    use super::Store;\n",
                "    use tokio::sync::Mutex;\n",
                "    pub async fn async_lock(m: &Mutex<Store>) {\n",
                "        m.lock().await.update();\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();

        // Notice `Store` and `Competing` BOTH define `update` and `lookup`, so
        // name-only fallback would be ambiguous and produce 0 links!
        let check_certain = |caller: &str, expected: &[(&str, usize)]| {
            let edges = method_edges_from(&index, caller);
            for &(target, line) in expected {
                assert!(
                    edges.contains(&(target.to_owned(), line, false)),
                    "missing certain edge ({target}, line {line}) in {caller}: {edges:?}"
                );
            }
            assert!(
                !edges.iter().any(|(to, _, _)| to.contains("Competing")),
                "unexpected Competing edge in {caller}: {edges:?}"
            );
        };

        check_certain(
            "locks::mutex_and_option_lock",
            &[
                ("locks::Store::lookup", 33),
                ("locks::Store::update", 35),
                ("locks::Store::update", 38),
                ("locks::Store::lookup", 41),
            ],
        );
        check_certain(
            "locks::rwlock_cells_and_deref",
            &[
                ("locks::Store::lookup", 54),
                ("locks::Store::update", 55),
                ("locks::Store::lookup", 56),
                ("locks::Store::update", 57),
                ("locks::Store::lookup", 58),
                ("locks::Store::lookup", 59),
                ("locks::Store::update", 61),
                ("locks::Store::lookup", 63),
                ("locks::Store::update", 64),
                ("locks::Store::lookup", 65),
                ("locks::Store::update", 66),
                ("locks::Store::lookup", 67),
                ("locks::Store::update", 68),
                ("locks::Store::lookup", 69),
                ("locks::Store::update", 70),
                ("locks::Store::lookup", 72),
            ],
        );
        check_certain(
            "locks::passthrough_calls",
            &[
                ("locks::Store::update", 75),
                ("locks::Store::lookup", 76),
                ("locks::Store::lookup", 78),
                ("locks::Store::lookup", 79),
            ],
        );
        check_certain("locks::pl::direct_lock", &[("locks::Store::update", 85)]);
        check_certain("locks::tk::async_lock", &[("locks::Store::update", 92)]);

        // Warm reopen from `.justless/index.bin` matches cold open identically.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(
            method_edges_from(&warm, "locks::passthrough_calls"),
            method_edges_from(&index, "locks::passthrough_calls")
        );
        assert_eq!(
            method_edges_from(&warm, "locks::rwlock_cells_and_deref"),
            method_edges_from(&index, "locks::rwlock_cells_and_deref")
        );
    }

    #[test]
    fn resolves_collections_maps_loops_indexing_and_closures_as_certain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"colls\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};\n",
                "\n",
                "pub struct Key;\n",
                "pub struct Item;\n",
                "pub struct Other;\n",
                "impl Key {\n",
                "    pub fn tag(&self) -> usize { 1 }\n",
                "}\n",
                "impl Item {\n",
                "    pub fn new() -> Self { Item }\n",
                "    pub fn run(&self) {}\n",
                "    pub fn is_valid(&self) -> bool { true }\n",
                "    pub fn to_other(&self) -> Other { Other }\n",
                "    pub fn maybe_other(&self) -> Option<Other> { Some(Other) }\n",
                "}\n",
                "impl Other {\n",
                "    pub fn run(&self) {}\n",
                "    pub fn tag(&self) -> usize { 2 }\n",
                "    pub fn is_valid(&self) -> bool { false }\n",
                "}\n",
                "pub fn loops_and_indexing(\n",
                "    items: Vec<Item>,\n",
                "    slice: &[Item],\n",
                "    deque: VecDeque<Item>,\n",
                "    set: HashSet<Item>,\n",
                "    mut map: HashMap<Key, Item>,\n",
                "    btree: BTreeMap<Key, Item>,\n",
                ") {\n",
                "    items[0].run();\n",
                "    slice[1].run();\n",
                "    map[&Key].run();\n",
                "    for x in &items {\n",
                "        x.run();\n",
                "    }\n",
                "    for x in deque.iter() {\n",
                "        x.run();\n",
                "    }\n",
                "    for x in &set {\n",
                "        x.run();\n",
                "    }\n",
                "    for (k, v) in &map {\n",
                "        let _ = k.tag();\n",
                "        v.run();\n",
                "    }\n",
                "    for v in btree.values() {\n",
                "        v.run();\n",
                "    }\n",
                "    for k in map.keys() {\n",
                "        let _ = k.tag();\n",
                "    }\n",
                "    for (_i, x) in slice.iter().enumerate() {\n",
                "        x.run();\n",
                "    }\n",
                "    if let Some(v) = map.get(&Key) {\n",
                "        v.run();\n",
                "    }\n",
                "    map.entry(Key).and_modify(|v| v.run()).or_insert(Item::new()).run();\n",
                "}\n",
                "pub fn closure_combinators(\n",
                "    items: &[Item],\n",
                "    opt: Option<Item>,\n",
                "    res: Result<Item, ()>,\n",
                ") {\n",
                "    let _ = items.iter().map(|x| x.run()).count();\n",
                "    let _ = items.iter().filter(|x| x.is_valid()).find(|x| x.is_valid());\n",
                "    items.iter().for_each(|x| x.run());\n",
                "    let _ = items.iter().any(|x| x.is_valid());\n",
                "    let _ = items.iter().all(|x| x.is_valid());\n",
                "    let _ = items.iter().map(|x| x.to_other()).for_each(|y| y.run());\n",
                "    let _ = items.iter().filter_map(|x| x.maybe_other()).for_each(|y| y.run());\n",
                "    let _ = items[..1].iter().map(|x| x.run()).count();\n",
                "    let _ = opt.as_ref().map(|x| x.run());\n",
                "    let _ = opt.and_then(|x| x.maybe_other());\n",
                "    let _ = res.map(|x| x.run());\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();

        let loop_edges = method_edges_from(&index, "colls::loops_and_indexing");
        for expected in [
            ("colls::Item::run", 29),
            ("colls::Item::run", 30),
            ("colls::Item::run", 31),
            ("colls::Item::run", 33),
            ("colls::Item::run", 36),
            ("colls::Item::run", 39),
            ("colls::Key::tag", 42),
            ("colls::Item::run", 43),
            ("colls::Item::run", 46),
            ("colls::Key::tag", 49),
            ("colls::Item::run", 52),
            ("colls::Item::run", 55),
            ("colls::Item::run", 57),
        ] {
            assert!(
                loop_edges.contains(&(expected.0.to_owned(), expected.1, false)),
                "missing certain edge {expected:?} in loops_and_indexing: {loop_edges:?}"
            );
        }

        let closure_edges = method_edges_from(&index, "colls::closure_combinators");
        for expected in [
            ("colls::Item::run", 64),
            ("colls::Item::is_valid", 65),
            ("colls::Item::run", 66),
            ("colls::Item::is_valid", 67),
            ("colls::Item::is_valid", 68),
            ("colls::Item::to_other", 69),
            ("colls::Other::run", 69),
            ("colls::Item::maybe_other", 70),
            ("colls::Other::run", 70),
            ("colls::Item::run", 71),
            ("colls::Item::run", 72),
            ("colls::Item::maybe_other", 73),
            ("colls::Item::run", 74),
        ] {
            assert!(
                closure_edges.contains(&(expected.0.to_owned(), expected.1, false)),
                "missing certain edge {expected:?} in closure_combinators: {closure_edges:?}"
            );
        }

        // Warm reopen matches cold open identically.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(
            method_edges_from(&warm, "colls::loops_and_indexing"),
            loop_edges
        );
        assert_eq!(
            method_edges_from(&warm, "colls::closure_combinators"),
            closure_edges
        );
    }

    #[test]
    fn non_deref_wrappers_and_wrapper_methods_never_produce_spurious_inner_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"guard\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "use std::borrow::Cow;\n",
                "use std::cell::{Cell, RefCell};\n",
                "use std::collections::HashMap;\n",
                "use std::sync::{Arc, Mutex, OnceLock, RwLock};\n",
                "\n",
                "#[derive(Clone)]\n",
                "pub struct Target;\n",
                "impl Target {\n",
                "    pub fn lock(&self) {}\n",
                "    pub fn borrow(&self) {}\n",
                "    pub fn get(&self) {}\n",
                "    pub fn clone(&self) -> Self { Target }\n",
                "    pub fn into_owned(self) -> Self { self }\n",
                "    pub fn solo(&self) {}\n",
                "}\n",
                "pub fn check_guards(\n",
                "    m: &Mutex<Target>,\n",
                "    rw: &RwLock<Target>,\n",
                "    rc: &RefCell<Target>,\n",
                "    cell: &Cell<Target>,\n",
                "    once: &OnceLock<Target>,\n",
                "    arc: &Arc<Target>,\n",
                "    cow: Cow<'_, Target>,\n",
                "    vec: &Vec<Target>,\n",
                "    map: &HashMap<u32, Target>,\n",
                ") {\n",
                "    let r = m.lock();\n",
                "    r.solo();\n",
                "    m.solo();\n",
                "    rw.solo();\n",
                "    let _ = rc.borrow();\n",
                "    rc.solo();\n",
                "    cell.solo();\n",
                "    let _ = once.get();\n",
                "    once.solo();\n",
                "    let _ = arc.clone();\n",
                "    let _ = cow.into_owned();\n",
                "    vec.solo();\n",
                "    map.solo();\n",
                "    let err = m.lock().unwrap_err();\n",
                "    err.solo();\n",
                "    err.into_inner().solo();\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = canonical_workspace(root);
        let index = Index::open(&ws).unwrap();
        let edges = method_edges_from(&index, "guard::check_guards");

        // ONLY line 42 (`err.into_inner().solo()`, after recovering the guard
        // from `PoisonError`) may link to `Target::solo` — none of the direct
        // wrapper calls (`m.lock()`, `rc.borrow()`, `once.get()`, `arc.clone()`,
        // `cow.into_owned()`, un-unwrapped `r.solo()`, `m.solo()`, `vec.solo()`,
        // `map.solo()`, or `err.solo()`) may spuriously link to `Target`!
        assert_eq!(
            edges,
            vec![("guard::Target::solo".to_owned(), 42, false)],
            "unexpected wrapper method links: {edges:?}"
        );
    }
}

#[cfg(test)]
mod polyglot_graph_and_routes_tests {
    use super::*;

    fn canonical_ws(root: &Path) -> Workspace {
        let root = root.canonicalize().unwrap();
        Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root,
        }
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let full = root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
    }

    fn edges_from(index: &Index, from: &str) -> Vec<(String, Kind, bool)> {
        let id = index.select(from).unwrap();
        index
            .outgoing(id)
            .map(|e| {
                (
                    index.definitions[e.to].qualified.clone(),
                    e.kind,
                    e.inferred,
                )
            })
            .collect()
    }

    #[test]
    fn go_method_owners_package_imports_siblings_and_gomod_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_tree(
            root,
            &[
                ("go.mod", "module example.com/demo\n\ngo 1.22\n"),
                (
                    "billing/types.go",
                    concat!(
                        "package billing\n\n",
                        "type Server struct{}\n",
                        "type Client struct{}\n",
                        "func Helper() int { return 1 }\n",
                    ),
                ),
                (
                    "billing/methods.go",
                    concat!(
                        "package billing\n\n",
                        "func (s *Server) Save() int { return Helper() }\n",
                        "func (c *Client) Save() int { return 2 }\n",
                        "func (s *Server) Run() int { return s.Save() }\n",
                    ),
                ),
                (
                    "other/other.go",
                    concat!(
                        "package other\n\n",
                        "func Helper() int { return 9 }\n",
                        "func Println(s string) {}\n",
                    ),
                ),
                (
                    "main.go",
                    concat!(
                        "package main\n\n",
                        "import (\n",
                        "\t\"fmt\"\n",
                        "\t\"example.com/demo/billing\"\n",
                        ")\n\n",
                        "func entry() {\n",
                        "\ts := &billing.Server{}\n",
                        "\ts.Save()\n",
                        "\tc := billing.Client{}\n",
                        "\tc.Save()\n",
                        "\tbilling.Helper()\n",
                        "\tfmt.Println(\"hi\")\n",
                        "}\n",
                    ),
                ),
            ],
        );
        let ws = canonical_ws(root);
        let index = Index::open(&ws).unwrap();

        // Go methods are owner-qualified (`Server::Save` vs `Client::Save`) and do not collide.
        assert!(index.select("billing/methods.go::Server::Save").is_ok());
        assert!(index.select("billing/methods.go::Client::Save").is_ok());
        assert!(index.select("Server::Save").is_ok());
        assert!(index.select("Client::Save").is_ok());

        // `s.Save()` inside `Server::Run` resolves ONLY to `Server::Save` as certain.
        let run_edges = edges_from(&index, "Server::Run");
        assert!(
            run_edges.contains(&("billing/methods.go::Server::Save".into(), Kind::Call, false)),
            "{run_edges:?}"
        );
        assert!(
            !run_edges
                .iter()
                .any(|(to, _, _)| to.ends_with("Client::Save")),
            "{run_edges:?}"
        );

        // Same-package sibling call disambiguates `billing/types.go::Helper` vs `other/other.go::Helper`.
        let save_edges = edges_from(&index, "Server::Save");
        assert!(
            save_edges.contains(&("billing/types.go::Helper".into(), Kind::Call, true)),
            "{save_edges:?}"
        );

        // `go.mod`-backed import resolves `billing.Helper()`, `billing.Server::Save`,
        // `billing.Client::Save` as certain, and never links `fmt.Println` to `other/other.go::Println`.
        let entry_edges = edges_from(&index, "main.go::entry");
        for expected in [
            ("billing/methods.go::Server::Save", Kind::Call, false),
            ("billing/methods.go::Client::Save", Kind::Call, false),
            ("billing/types.go::Helper", Kind::Call, false),
        ] {
            assert!(
                entry_edges.contains(&(expected.0.into(), expected.1, expected.2)),
                "missing {expected:?} in {entry_edges:?}"
            );
        }
        assert!(
            !entry_edges.iter().any(|(to, _, _)| to.ends_with("Println")),
            "fmt.Println must not link to workspace Println: {entry_edges:?}"
        );

        // Warm open matches cold open.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        assert_eq!(edges_from(&warm, "main.go::entry"), entry_edges);

        // Editing `go.mod` module path invalidates `index.bin` and drops the stale module match.
        fs::write(
            root.join("go.mod"),
            "module example.com/renamed\n\ngo 1.22\n",
        )
        .unwrap();
        let after_edit = Index::open(&ws).unwrap();
        let after_edges = edges_from(&after_edit, "main.go::entry");
        assert!(
            !after_edges
                .iter()
                .any(|(to, _, inf)| to == "billing/types.go::Helper" && !*inf),
            "changing go.mod must invalidate cached go.mod resolution: {after_edges:?}"
        );
    }

    #[test]
    fn polyglot_method_receivers_and_negative_soundness() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_tree(
            root,
            &[
                (
                    "web/services.ts",
                    concat!(
                        "export class Repo { persist() {} }\n",
                        "export class OrderService {\n",
                        "  constructor() { this.repo = new Repo(); }\n",
                        "  validate() {}\n",
                        "  save() { this.validate(); this.repo.persist(); }\n",
                        "  static create() {}\n",
                        "}\n",
                        "export class AuditService {\n",
                        "  save() {}\n",
                        "  onlyAudit() {}\n",
                        "}\n",
                        "export class Empty {}\n",
                        "export function topOnly() {}\n",
                        "export function run(raw: any) {\n",
                        "  const svc = new OrderService();\n",
                        "  svc.save();\n",
                        "  OrderService.create();\n",
                        "  const e = new Empty();\n",
                        "  e.topOnly();\n",
                        "  raw.save();\n",
                        "  raw.onlyAudit();\n",
                        "}\n",
                    ),
                ),
                (
                    "py/services.py",
                    concat!(
                        "class Repo:\n",
                        "    def persist(self): pass\n",
                        "class OrderService:\n",
                        "    def __init__(self):\n",
                        "        self.repo = Repo()\n",
                        "    def validate(self): pass\n",
                        "    def save(self):\n",
                        "        self.validate()\n",
                        "        self.repo.persist()\n",
                        "class AuditService:\n",
                        "    def save(self): pass\n",
                        "def run(raw):\n",
                        "    svc = OrderService()\n",
                        "    svc.save()\n",
                        "    raw.save()\n",
                    ),
                ),
            ],
        );
        let ws = canonical_ws(root);
        let index = Index::open(&ws).unwrap();

        let ts_save = edges_from(&index, "web/services.ts::OrderService::save");
        assert!(
            ts_save.contains(&(
                "web/services.ts::OrderService::validate".into(),
                Kind::Call,
                false
            )),
            "{ts_save:?}"
        );
        assert!(
            ts_save.contains(&("web/services.ts::Repo::persist".into(), Kind::Call, false)),
            "{ts_save:?}"
        );

        let ts_run = edges_from(&index, "web/services.ts::run");
        assert!(
            ts_run.contains(&(
                "web/services.ts::OrderService::save".into(),
                Kind::Call,
                false
            )),
            "{ts_run:?}"
        );
        assert!(
            ts_run.contains(&(
                "web/services.ts::OrderService::create".into(),
                Kind::Call,
                false
            )),
            "{ts_run:?}"
        );
        // Negative soundness: untyped `raw.save()` must NOT guess `AuditService::save`;
        // `raw.onlyAudit()` must stay `inferred: true`; `e.topOnly()` must NEVER link to top-level `topOnly`.
        assert!(
            !ts_run
                .iter()
                .any(|(to, _, _)| to.ends_with("AuditService::save")),
            "{ts_run:?}"
        );
        assert!(
            ts_run.contains(&(
                "web/services.ts::AuditService::onlyAudit".into(),
                Kind::Call,
                true
            )),
            "{ts_run:?}"
        );
        assert!(
            !ts_run.iter().any(|(to, _, _)| to.ends_with("::topOnly")),
            "qualified method call must never link to top-level function: {ts_run:?}"
        );

        let py_save = edges_from(&index, "py/services.py::OrderService::save");
        assert!(
            py_save.contains(&(
                "py/services.py::OrderService::validate".into(),
                Kind::Call,
                false
            )),
            "{py_save:?}"
        );
        assert!(
            py_save.contains(&("py/services.py::Repo::persist".into(), Kind::Call, false)),
            "{py_save:?}"
        );
        let py_run = edges_from(&index, "py/services.py::run");
        assert!(
            py_run.contains(&(
                "py/services.py::OrderService::save".into(),
                Kind::Call,
                false
            )),
            "{py_run:?}"
        );
        assert!(
            !py_run
                .iter()
                .any(|(to, _, _)| to.ends_with("AuditService::save")),
            "{py_run:?}"
        );
    }

    #[test]
    fn transitive_barrels_namespaces_tsconfig_aliases_python_and_ruby_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_tree(
            root,
            &[
                (
                    "tsconfig.json",
                    concat!(
                        "{\n",
                        "  // JSONC comment and trailing comma\n",
                        "  \"compilerOptions\": {\n",
                        "    \"baseUrl\": \"src\",\n",
                        "    \"paths\": {\n",
                        "      \"@/*\": [\"*\"],\n",
                        "    },\n",
                        "  }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/core/impl.ts",
                    "export function compute() { return 42; }\n",
                ),
                ("src/core/mid.ts", "export * from './impl';\n"),
                (
                    "src/barrel/index.ts",
                    "export { compute as calc } from '../core/mid';\nexport * as coreNs from '../core/impl';\n",
                ),
                // Cyclic barrel must terminate cleanly without stack overflow.
                ("src/cycle/a.ts", "export * from './b';\n"),
                ("src/cycle/b.ts", "export * from './a';\n"),
                (
                    "src/app.ts",
                    concat!(
                        "import { calc, coreNs } from '@/barrel';\n",
                        "import * as barrelNs from '@/barrel';\n",
                        "import { missing } from './cycle/a';\n",
                        "export function run() {\n",
                        "  calc();\n",
                        "  barrelNs.calc();\n",
                        "  coreNs.compute();\n",
                        "  missing();\n",
                        "}\n",
                    ),
                ),
                // Python `__init__.py` re-exports, `import pkg.sub as s`, `import pkg.sub`, `from pkg import *`.
                ("pypkg/sub.py", "def helper():\n    return 1\n"),
                ("pypkg/__init__.py", "from .sub import *\n"),
                (
                    "py_consumer.py",
                    concat!(
                        "from pypkg import helper\n",
                        "import pypkg.sub as s\n",
                        "import pypkg.sub\n",
                        "def run_py():\n",
                        "    helper()\n",
                        "    s.helper()\n",
                        "    pypkg.sub.helper()\n",
                    ),
                ),
                (
                    "py_star.py",
                    "from pypkg import *\ndef run_star():\n    return helper()\n",
                ),
                // Ruby `require_relative`.
                ("rb/helper.rb", "def rb_work\n  1\nend\n"),
                (
                    "rb/app.rb",
                    "require_relative './helper'\ndef run_rb\n  rb_work\nend\n",
                ),
            ],
        );

        let ws = canonical_ws(root);
        let index = Index::open(&ws).unwrap();

        let ts_run = edges_from(&index, "src/app.ts::run");
        let compute_hits: Vec<_> = ts_run
            .iter()
            .filter(|(to, kind, inf)| {
                to == "src/core/impl.ts::compute" && *kind == Kind::Call && !*inf
            })
            .collect();
        assert_eq!(
            compute_hits.len(),
            3,
            "expected calc(), barrelNs.calc(), and coreNs.compute() to resolve as certain: {ts_run:?}"
        );

        let py_run = edges_from(&index, "py_consumer.py::run_py");
        let py_hits = py_run
            .iter()
            .filter(|(to, kind, inf)| to == "pypkg/sub.py::helper" && *kind == Kind::Call && !*inf)
            .count();
        assert_eq!(py_hits, 3, "{py_run:?}");

        let py_star = edges_from(&index, "py_star.py::run_star");
        assert!(
            py_star.contains(&("pypkg/sub.py::helper".into(), Kind::Call, false)),
            "{py_star:?}"
        );

        let rb_run = edges_from(&index, "rb/app.rb::run_rb");
        assert!(
            rb_run.contains(&("rb/helper.rb::rb_work".into(), Kind::Call, false)),
            "{rb_run:?}"
        );

        // Editing `tsconfig.json` invalidates `index.bin` and updates alias target.
        write_tree(
            root,
            &[(
                "alt/barrel/index.ts",
                "export function calc() { return 99; }\n",
            )],
        );
        fs::write(
            root.join("tsconfig.json"),
            "{\"compilerOptions\":{\"baseUrl\":\"alt\",\"paths\":{\"@/*\":[\"*\"]}}}\n",
        )
        .unwrap();
        let after = Index::open(&ws).unwrap();
        let after_run = edges_from(&after, "src/app.ts::run");
        assert!(
            after_run.contains(&("alt/barrel/index.ts::calc".into(), Kind::Call, false)),
            "tsconfig.json edit must invalidate index.bin: {after_run:?}"
        );
    }

    #[test]
    fn cross_layer_http_routes_avoid_method_collision_and_link_across_frameworks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_tree(
            root,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                (
                    "src/lib.rs",
                    concat!(
                        "pub async fn get_job() {}\n",
                        "pub async fn del_job() {}\n",
                        "#[actix_web::get(\"/api/tasks/{id}\")]\n",
                        "pub async fn get_task() {}\n",
                        "pub fn build_router() {\n",
                        "    let _r = Router::new().route(\"/api/jobs/:id\", get(get_job).delete(del_job));\n",
                        "}\n",
                    ),
                ),
                (
                    "backend/orders.py",
                    concat!(
                        "from fastapi import APIRouter\n",
                        "router = APIRouter(prefix=\"/api\")\n",
                        "@router.get(\"/orders\")\n",
                        "def list_orders(): return []\n",
                        "@router.post(\"/orders\")\n",
                        "def create_order(): return {}\n",
                        "@router.get(\"/orders/{order_id}\")\n",
                        "def get_order(order_id): return {}\n",
                    ),
                ),
                (
                    "server/express.ts",
                    concat!(
                        "export function getUser() {}\n",
                        "export function register(app: any) {\n",
                        "  app.get('/api/users/:id', getUser);\n",
                        "}\n",
                    ),
                ),
                (
                    "app/api/invoices/[id]/route.ts",
                    concat!(
                        "export async function GET() { return null; }\n",
                        "export async function POST() { return null; }\n",
                    ),
                ),
                (
                    "goapi/routes.go",
                    concat!(
                        "package goapi\n",
                        "func getItem() {}\n",
                        "func mount(r *Router) {\n",
                        "\tapi := r.Group(\"/api\")\n",
                        "\tapi.GET(\"/items/:id\", getItem)\n",
                        "}\n",
                    ),
                ),
                (
                    "frontend/client.ts",
                    concat!(
                        "export async function loadAll(id: string, opts: any) {\n",
                        "  await fetch('/api/orders');\n",
                        "  await fetch('/api/orders', { method: 'POST' });\n",
                        "  await axios.post('/api/orders', { total: 1 });\n",
                        "  await fetch(`/api/orders/${id}?expand=1#top`);\n",
                        "  await fetch('/api/orders', opts);\n",
                        "  await fetch('/api/orders', { method: 'DELETE' });\n",
                        "  await fetch(`/api/users/${id}`);\n",
                        "  await fetch(`/api/items/${id}`);\n",
                        "  await fetch(`/api/jobs/${id}`);\n",
                        "  await axios.delete(`/api/jobs/${id}`);\n",
                        "  await fetch(`/api/tasks/${id}`);\n",
                        "  await fetch(`/api/invoices/${id}`);\n",
                        "  await axios.post(`/api/invoices/${id}`, {});\n",
                        "}\n",
                    ),
                ),
            ],
        );

        let ws = canonical_ws(root);
        let index = Index::open(&ws).unwrap();
        let route_edges: Vec<(String, usize, bool)> = {
            let id = index.select("frontend/client.ts::loadAll").unwrap();
            index
                .outgoing(id)
                .filter(|e| e.kind == Kind::Route)
                .map(|e| {
                    (
                        index.definitions[e.to].qualified.clone(),
                        e.location.start,
                        e.inferred,
                    )
                })
                .collect()
        };

        for expected in [
            // GET and POST on `/api/orders` do NOT collide.
            ("backend/orders.py::list_orders", 2, true),
            ("backend/orders.py::create_order", 3, true),
            ("backend/orders.py::create_order", 4, true),
            // Parameterized template URL with `?expand=1#top` links to `{order_id}`.
            ("backend/orders.py::get_order", 5, true),
            // Express, Go Gin, Rust Axum GET & DELETE, Rust Actix, Next.js App Router GET & POST.
            ("server/express.ts::getUser", 8, true),
            ("goapi/routes.go::getItem", 9, true),
            ("api::get_job", 10, true),
            ("api::del_job", 11, true),
            ("api::get_task", 12, true),
            ("app/api/invoices/[id]/route.ts::GET", 13, true),
            ("app/api/invoices/[id]/route.ts::POST", 14, true),
        ] {
            assert!(
                route_edges.contains(&(expected.0.into(), expected.1, expected.2)),
                "missing {expected:?} in {route_edges:?}"
            );
        }
        // Negative soundness: unknown-method `fetch('/api/orders', opts)` on L6 does NOT guess
        // between GET and POST, and `DELETE /api/orders` on L7 does NOT link to GET/POST.
        assert!(
            !route_edges
                .iter()
                .any(|(_, line, _)| *line == 6 || *line == 7),
            "ambiguous or unmatched HTTP method must not link: {route_edges:?}"
        );

        // Warm reopen from `.justless/index.bin` preserves every Rust + polyglot route edge.
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);
        let warm_edges: Vec<(String, usize, bool)> = {
            let id = warm.select("frontend/client.ts::loadAll").unwrap();
            warm.outgoing(id)
                .filter(|e| e.kind == Kind::Route)
                .map(|e| {
                    (
                        warm.definitions[e.to].qualified.clone(),
                        e.location.start,
                        e.inferred,
                    )
                })
                .collect()
        };
        assert_eq!(warm_edges, route_edges);
    }

    #[test]
    fn corrupt_rust_route_handler_and_import_flags_are_rejected_on_decode() {
        let mut cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        cache.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "r1".into(),
                syntax: Syntax {
                    routes: vec![rust_syntax::RustRoute {
                        method: Some(HttpMethod::Get),
                        path: "/boom".into(),
                        handler: RouteHandler::Symbol(999),
                    }],
                    ..Syntax::default()
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &cache,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let encoded = binary::encode(&cache, &BTreeMap::new(), &assembled);
        let sections = binary::split_sections(&encoded).unwrap();
        let err = binary::decode_raw_cache(sections.raw)
            .err()
            .expect("corrupt rust route handler index must fail decode");
        assert!(
            err.to_string().contains("invalid rust route handler"),
            "unexpected error: {err:#}"
        );
    }
}

#[cfg(test)]
mod related_tests_and_module_tests {
    use super::*;
    use tempfile::TempDir;

    fn make_workspace(files: &[(&str, &str)]) -> (TempDir, Workspace) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (rel, body) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, body).unwrap();
        }
        let ws = Workspace::discover(Some(&root)).unwrap();
        (dir, ws)
    }

    #[test]
    fn type_and_trait_related_tests_surface_direct_refs_owned_methods_and_callers() {
        let manifest = "[package]\nname = \"typedemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod extra;\n\n",
            "pub struct Cache {\n    pub cap: usize,\n}\n\n",
            "impl Cache {\n",
            "    pub fn new(cap: usize) -> Self { Self { cap } }\n",
            "    pub fn put(&mut self, v: usize) -> usize { self.cap + v }\n",
            "    pub fn get(&self) -> usize { self.cap }\n",
            "}\n\n",
            "pub struct Holder {\n    pub inner: Cache,\n}\n\n",
            "pub fn run_pipeline(c: &Cache) -> usize { c.get() }\n\n",
            "pub enum Mode { Fast, Safe }\n",
            "pub fn mode_code(m: Mode) -> u8 {\n",
            "    match m { Mode::Fast => 1, Mode::Safe => 2 }\n",
            "}\n\n",
            "pub trait Formatter {\n",
            "    fn format(&self) -> usize;\n",
            "}\n",
            "pub fn render<F: Formatter>(f: &F) -> usize { f.format() }\n\n",
            "pub type TokenId = u64;\n",
            "pub fn verify_token(id: TokenId) -> bool { id > 0 }\n\n",
            "#[cfg(test)]\nmod tests {\n",
            "    use super::*;\n",
            "    struct Dummy;\n",
            "    impl Formatter for Dummy { fn format(&self) -> usize { 1 } }\n",
            "    #[test]\n    fn direct_cache_ref() { let _c = Cache { cap: 1 }; }\n",
            "    #[test]\n    fn calls_cache_put() { let mut c = Cache::new(2); assert_eq!(c.put(3), 5); }\n",
            "    #[test]\n    fn calls_pipeline() { let c = Cache::new(4); assert_eq!(run_pipeline(&c), 4); }\n",
            "    #[test]\n    fn checks_mode() { assert_eq!(mode_code(Mode::Fast), 1); }\n",
            "    #[test]\n    fn checks_mode_indirect() { assert_eq!(extra::indirect_mode(), 2); }\n",
            "    #[test]\n    fn checks_trait() { assert_eq!(render(&Dummy), 1); }\n",
            "    #[test]\n    fn checks_alias() { assert!(verify_token(9)); }\n",
            "}\n",
        );
        let extra = concat!(
            "use crate::{Cache, Mode, mode_code};\n",
            "pub fn indirect_mode() -> u8 { mode_code(Mode::Safe) }\n",
            "pub fn excluded_bridge(c: &Cache) -> usize { c.get() }\n",
            "#[test]\nfn excluded_test() { let c = Cache::new(1); assert_eq!(excluded_bridge(&c), 1); }\n",
        );
        let ts = concat!(
            "export interface PricingRule { rate: number; }\n",
            "export class OrderService {\n",
            "  create(n: number): number { return n + 1; }\n",
            "}\n",
            "export function applyRule(r: PricingRule): number { return r.rate; }\n",
        );
        let ts_test = concat!(
            "import { OrderService, applyRule } from './orders';\n",
            "test('order service create', () => {\n",
            "  const svc = new OrderService();\n",
            "  svc.create(1);\n",
            "});\n",
            "test('pricing rule helper', () => {\n",
            "  applyRule({ rate: 2 });\n",
            "});\n",
        );

        let (_dir, ws) = make_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/extra.rs", extra),
            ("web/orders.ts", ts),
            ("web/orders.test.ts", ts_test),
        ]);
        let index = Index::open(&ws).unwrap();

        let test_names = |sym: &str, keep: &dyn Fn(&str) -> bool| -> BTreeMap<String, usize> {
            let id = index.select(sym).unwrap();
            index
                .related_tests_where(id, 32, keep)
                .into_iter()
                .map(|(tid, hops, _)| (index.definitions[tid].qualified.clone(), hops))
                .collect()
        };

        // Struct: direct ref + direct owned-method calls at hop 1, pipeline/extra callers too.
        let cache_tests = test_names("Cache", &|_| true);
        assert_eq!(
            cache_tests.get("typedemo::tests::direct_cache_ref"),
            Some(&1),
            "{cache_tests:?}"
        );
        assert_eq!(
            cache_tests.get("typedemo::tests::calls_cache_put"),
            Some(&1),
            "{cache_tests:?}"
        );
        assert_eq!(
            cache_tests.get("typedemo::tests::calls_pipeline"),
            Some(&1),
            "{cache_tests:?}"
        );
        assert_eq!(
            cache_tests.get("typedemo::extra::excluded_test"),
            Some(&1),
            "{cache_tests:?}"
        );

        // `--exclude` filter prevents reaching tests in excluded files.
        let filtered_cache_tests = test_names("Cache", &|f| f != "src/extra.rs");
        assert!(!filtered_cache_tests.contains_key("typedemo::extra::excluded_test"));
        assert!(filtered_cache_tests.contains_key("typedemo::tests::direct_cache_ref"));

        // Enum without methods: direct test ref at hop 1, indirect function caller at hop 2.
        let mode_tests = test_names("Mode", &|_| true);
        assert_eq!(
            mode_tests.get("typedemo::tests::checks_mode"),
            Some(&1),
            "{mode_tests:?}"
        );
        assert_eq!(
            mode_tests.get("typedemo::tests::checks_mode_indirect"),
            Some(&2),
            "{mode_tests:?}"
        );

        // Trait: bound function `render<F: Formatter>` links `checks_trait` at hop 2.
        let trait_tests = test_names("Formatter", &|_| true);
        assert_eq!(
            trait_tests.get("typedemo::tests::checks_trait"),
            Some(&2),
            "{trait_tests:?}"
        );

        // Type alias: function using `TokenId` links `checks_alias` at hop 2.
        let alias_tests = test_names("TokenId", &|_| true);
        assert_eq!(
            alias_tests.get("typedemo::tests::checks_alias"),
            Some(&2),
            "{alias_tests:?}"
        );

        // TypeScript class & interface reach JS/TS test blocks.
        let ts_class_tests = test_names("OrderService", &|_| true);
        assert!(
            ts_class_tests
                .keys()
                .any(|k| k.contains("order service create")),
            "{ts_class_tests:?}"
        );
        let ts_iface_tests = test_names("PricingRule", &|_| true);
        assert!(
            ts_iface_tests
                .keys()
                .any(|k| k.contains("pricing rule helper")),
            "{ts_iface_tests:?}"
        );
    }

    #[test]
    fn deep_helper_chain_reaches_tests_beyond_8_hops_up_to_limit_and_prefers_shortest() {
        let manifest = "[package]\nname = \"deepdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let mut src = String::from("pub fn leaf(x: u32) -> u32 { x + 1 }\n");
        for i in 1..=16 {
            let prev = if i == 1 {
                "leaf".to_owned()
            } else {
                format!("step_{}", i - 1)
            };
            src.push_str(&format!("pub fn step_{i}(x: u32) -> u32 {{ {prev}(x) }}\n"));
        }
        src.push_str(concat!(
            "#[cfg(test)]\nmod tests {\n",
            "    use super::*;\n",
            "    #[test]\n    fn reaches_at_10_hops() { assert_eq!(step_9(1), 2); }\n",
            "    #[test]\n    fn reaches_at_16_hops() { assert_eq!(step_15(1), 2); }\n",
            "    #[test]\n    fn unreachable_at_17_hops() { assert_eq!(step_16(1), 2); }\n",
            "    #[test]\n    fn dual_path_shortest_wins() { assert_eq!(step_1(1) + step_9(1), 4); }\n",
            "}\n",
        ));

        let (_dir, ws) = make_workspace(&[("Cargo.toml", manifest), ("src/lib.rs", &src)]);
        let index = Index::open(&ws).unwrap();
        let leaf_id = index.select("leaf").unwrap();
        let results = index.related_tests(leaf_id, 16);

        let by_name: BTreeMap<&str, usize> = results
            .iter()
            .map(|&(tid, hops, _)| (index.definitions[tid].qualified.as_str(), hops))
            .collect();

        // Shortest path wins on dual-path test (2 hops, not 10).
        assert_eq!(
            by_name.get("deepdemo::tests::dual_path_shortest_wins"),
            Some(&2),
            "{by_name:?}"
        );
        // 10-hop and 16-hop tests are discovered cleanly beyond the old 8-hop ceiling.
        assert_eq!(
            by_name.get("deepdemo::tests::reaches_at_10_hops"),
            Some(&10),
            "{by_name:?}"
        );
        assert_eq!(
            by_name.get("deepdemo::tests::reaches_at_16_hops"),
            Some(&16),
            "{by_name:?}"
        );
        // 17-hop test is bounded out at MAX_RELATED_TEST_HOPS (16).
        assert!(
            !by_name.contains_key("deepdemo::tests::unreachable_at_17_hops"),
            "{by_name:?}"
        );
        // Results are ordered non-decreasing by hop count.
        let hops_seq: Vec<usize> = results.iter().map(|&(_, hops, _)| hops).collect();
        assert_eq!(hops_seq, vec![2, 10, 16]);
    }

    #[test]
    fn related_tests_prefers_certain_over_inferred_and_caps_mega_hub_without_starving_tests() {
        // Synthetic graph:
        // - `0`: HubType [struct]
        // - `1..=5000`: non-test functions referencing `0`
        // - `5001`: direct test referencing `0` (inferred = true first, then inferred = false)
        // - `5002`: direct test referencing `0` (certain)
        let mut definitions = Vec::with_capacity(5_003);
        definitions.push(Definition {
            qualified: "hub::HubType".into(),
            kind: "struct".into(),
            location: Location {
                file: "src/lib.rs".into(),
                start: 1,
                end: 3,
            },
            declaration: 1,
            test: false,
        });
        for i in 1..=5_000usize {
            definitions.push(Definition {
                qualified: format!("hub::caller_{i:04}"),
                kind: "function".into(),
                location: Location {
                    file: "src/lib.rs".into(),
                    start: i + 10,
                    end: i + 10,
                },
                declaration: i + 10,
                test: false,
            });
        }
        for (offset, name) in [(5_001usize, "test_diamond"), (5_002, "test_direct")] {
            definitions.push(Definition {
                qualified: format!("hub::tests::{name}"),
                kind: "function".into(),
                location: Location {
                    file: "src/lib.rs".into(),
                    start: offset + 10,
                    end: offset + 10,
                },
                declaration: offset + 10,
                test: true,
            });
        }
        let mut edges = Vec::with_capacity(5_003);
        let mut incoming = vec![Vec::new(); definitions.len()];
        let mut outgoing = vec![Vec::new(); definitions.len()];
        let mut add_edge = |from: usize, to: usize, kind: Kind, inferred: bool| {
            let eid = edges.len();
            edges.push(Edge {
                from: Some(from),
                to,
                kind,
                location: Location {
                    file: "src/lib.rs".into(),
                    start: 1,
                    end: 1,
                },
                inferred,
            });
            incoming[to].push(eid);
            outgoing[from].push(eid);
        };
        for i in 1..=5_000usize {
            add_edge(i, 0, Kind::Reference, false);
        }
        // Inferred edge appears BEFORE certain edge for test 5001; certain must win.
        add_edge(5_001, 0, Kind::Reference, true);
        add_edge(5_001, 0, Kind::Reference, false);
        add_edge(5_002, 0, Kind::Reference, false);

        let index = Index {
            definitions,
            edges,
            errors: BTreeMap::new(),
            refresh: Refresh::default(),
            files: BTreeMap::from([("src/lib.rs".into(), "d".into())]),
            fingerprints: BTreeMap::new(),
            justless: "justless".into(),
            by_file: BTreeMap::from([("src/lib.rs".into(), (0..5_003).collect())]),
            by_name: BTreeMap::new(),
            incoming,
            outgoing,
            external_trait_impls: BTreeMap::new(),
            source: None,
        };

        let found = index.related_tests(0, 16);
        assert_eq!(found, vec![(5_001, 1, false), (5_002, 1, false)]);
    }

    #[test]
    fn rust_module_info_resolves_file_dir_path_and_skips_inline_and_non_rust() {
        let manifest = "[package]\nname = \"modinfo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = concat!(
            "pub mod alpha;\n",
            "pub mod nested;\n",
            "#[path = \"alt/custom.rs\"]\n",
            "pub mod custom;\n",
            "pub mod inline_block {\n    pub fn inside() -> u32 { 1 }\n}\n",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn lib_test() { assert_eq!(super::alpha::work(), 1); }\n}\n",
        );
        let alpha = concat!(
            "pub fn work() -> u32 { 1 }\n",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn alpha_unit() { assert_eq!(super::work(), 1); }\n}\n",
        );
        let nested_mod = "pub mod child;\npub fn top() -> u32 { child::leaf() }\n";
        let nested_child = "pub fn leaf() -> u32 { 2 }\n";
        let custom = "pub fn special() -> u32 { 3 }\n";
        let ruby = "module Billing\n  def self.run; 1; end\nend\n";

        let (_dir, ws) = make_workspace(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", lib),
            ("src/alpha.rs", alpha),
            ("src/nested/mod.rs", nested_mod),
            ("src/nested/child.rs", nested_child),
            ("src/alt/custom.rs", custom),
            ("billing.rb", ruby),
        ]);
        let index = Index::open(&ws).unwrap();

        let alpha_id = index.select("modinfo::alpha").unwrap();
        let alpha_info = index.rust_module_info(alpha_id, |_| true).unwrap();
        assert_eq!(alpha_info.root_file, "src/alpha.rs");
        assert_eq!(alpha_info.files, BTreeSet::from(["src/alpha.rs".into()]));

        // `Index::related_tests` on a file-backed Rust module finds both in-module and external tests.
        let alpha_tests: BTreeSet<String> = index
            .related_tests(alpha_id, 16)
            .into_iter()
            .map(|(tid, _, _)| index.definitions[tid].qualified.clone())
            .collect();
        assert!(
            alpha_tests.contains("modinfo::alpha::tests::alpha_unit"),
            "{alpha_tests:?}"
        );
        assert!(
            alpha_tests.contains("modinfo::tests::lib_test"),
            "{alpha_tests:?}"
        );

        let nested_id = index.select("modinfo::nested").unwrap();
        let nested_info = index.rust_module_info(nested_id, |_| true).unwrap();
        assert_eq!(nested_info.root_file, "src/nested/mod.rs");
        assert_eq!(
            nested_info.files,
            BTreeSet::from(["src/nested/mod.rs".into(), "src/nested/child.rs".into()])
        );

        let custom_id = index.select("modinfo::custom").unwrap();
        let custom_info = index.rust_module_info(custom_id, |_| true).unwrap();
        assert_eq!(custom_info.root_file, "src/alt/custom.rs");

        // Inline Rust modules and non-Rust modules return `None`.
        let inline_id = index.select("modinfo::inline_block").unwrap();
        assert!(index.rust_module_info(inline_id, |_| true).is_none());
        let lib_tests_id = index.select("modinfo::tests").unwrap();
        assert!(index.rust_module_info(lib_tests_id, |_| true).is_none());
        let ruby_id = index.select("Billing").unwrap();
        assert!(index.rust_module_info(ruby_id, |_| true).is_none());
    }

    #[test]
    fn protobuf_schema_imports_nested_types_binary_cache_and_cross_language_links() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"orders_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "proto/common/money.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "package common;\n",
                "message Money {\n",
                "  string currency = 1;\n",
                "  int64 units = 2;\n",
                "}\n",
            ),
        );
        write(
            "proto/common/shared.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import public \"common/money.proto\";\n",
                "message Timestamp {\n",
                "  int64 unrelated_local_sec = 1;\n",
                "}\n",
            ),
        );
        write(
            "proto/orders/order.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "package acme.orders.v1;\n",
                "import \"common/shared.proto\";\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (Order);\n",
                "}\n",
                "message CreateOrderRequest {\n",
                "  repeated Order.LineItem items = 1;\n",
                "  google.protobuf.Timestamp requested_at = 2;\n",
                "}\n",
                "message Order {\n",
                "  message LineItem {\n",
                "    string sku = 1;\n",
                "    common.Money price = 2;\n",
                "  }\n",
                "  common.Money total = 1;\n",
                "  map<string, LineItem> by_sku = 2;\n",
                "  OrderStatus status = 3;\n",
                "}\n",
                "enum OrderStatus {\n",
                "  ORDER_STATUS_UNSPECIFIED = 0;\n",
                "  ORDER_STATUS_PAID = 1;\n",
                "}\n",
            ),
        );
        write(
            "src/lib.rs",
            concat!(
                "pub fn submit_order(req: pb::CreateOrderRequest) -> pb::Order {\n",
                "    pb::OrderServiceClient::CreateOrder(req)\n",
                "}\n",
                "#[test]\n",
                "fn test_submit_order() {\n",
                "    let _ = submit_order(todo!());\n",
                "}\n",
            ),
        );
        write(
            "web/client.ts",
            concat!(
                "import { CreateOrderRequest } from './gen/order_pb';\n",
                "export function sendOrder() {\n",
                "  return new CreateOrderRequest();\n",
                "}\n",
            ),
        );
        write(
            "app/worker.py",
            concat!(
                "import orders_pb2\n",
                "def dispatch_order():\n",
                "    return orders_pb2.CreateOrderRequest()\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        // Second open exercises the pre-assembled binary fast-path cache.
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let rpc_id = index
                .select("OrderService::CreateOrder")
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            let req_id = index.select("CreateOrderRequest").unwrap();
            let order_id = index.select("Order").unwrap();
            let line_item_id = index.select("Order::LineItem").unwrap();
            let status_id = index.select("OrderStatus").unwrap();
            let money_id = index.select("Money").unwrap();
            let local_ts_id = index.select("Timestamp").unwrap();

            assert_eq!(index.definitions[rpc_id].kind, "rpc");
            assert_eq!(index.definitions[order_id].kind, "message");
            assert_eq!(index.definitions[status_id].kind, "enum");

            // Certain schema-to-schema edges: RPC -> request/response, message -> nested/imported.
            let has_certain = |from: usize, to: usize| {
                index
                    .outgoing(from)
                    .any(|e| e.to == to && !e.inferred && e.kind == Kind::Reference)
            };
            assert!(has_certain(rpc_id, req_id), "{label}: rpc -> req");
            assert!(has_certain(rpc_id, order_id), "{label}: rpc -> order");
            assert!(
                has_certain(req_id, line_item_id),
                "{label}: req -> Order::LineItem"
            );
            assert!(
                has_certain(order_id, money_id),
                "{label}: order -> transitive import public Money"
            );
            assert!(
                has_certain(order_id, line_item_id),
                "{label}: order -> map<string, LineItem>"
            );
            assert!(
                has_certain(order_id, status_id),
                "{label}: order -> OrderStatus"
            );
            assert!(
                has_certain(line_item_id, money_id),
                "{label}: Order::LineItem -> Money"
            );

            // `google.protobuf.Timestamp` must NOT link to an unrelated workspace `Timestamp`
            // unless that well-known file was actually imported.
            assert!(
                !index.outgoing(req_id).any(|e| e.to == local_ts_id),
                "{label}: WKT google.protobuf.Timestamp falsely linked to unrelated Timestamp"
            );

            // Multi-hop certain path across `.proto` files: RPC -> Order -> Money.
            let path = index.path(rpc_id, money_id).expect("rpc -> Money path");
            assert_eq!(path.len(), 2, "{label}: {path:?}");
            assert!(
                path.iter().all(|(e, _)| !e.inferred),
                "{label}: schema path must be certain"
            );

            // Cross-language Rust -> Protobuf edges (`inferred: true`) and test reachability.
            let rust_fn = index.select("submit_order").unwrap();
            assert!(
                index
                    .outgoing(rust_fn)
                    .any(|e| e.to == req_id && e.inferred),
                "{label}: Rust -> CreateOrderRequest"
            );
            assert!(
                index
                    .outgoing(rust_fn)
                    .any(|e| e.to == order_id && e.inferred),
                "{label}: Rust -> Order"
            );
            assert!(
                index
                    .outgoing(rust_fn)
                    .any(|e| e.to == rpc_id && e.inferred),
                "{label}: Rust OrderServiceClient::CreateOrder -> OrderService::CreateOrder"
            );
            let tests: Vec<&str> = index
                .related_tests(req_id, 8)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                tests.iter().any(|t| t.ends_with("test_submit_order")),
                "{label}: related_tests(CreateOrderRequest) missed test_submit_order: {tests:?}"
            );

            if Grammar::TypeScript.is_available() {
                let ts_fn = index.select("sendOrder").unwrap();
                assert!(
                    index.outgoing(ts_fn).any(|e| e.to == req_id && e.inferred),
                    "{label}: TS -> CreateOrderRequest"
                );
            }
            if Grammar::Python.is_available() {
                let py_fn = index.select("dispatch_order").unwrap();
                assert!(
                    index.outgoing(py_fn).any(|e| e.to == req_id && e.inferred),
                    "{label}: Python external_ns orders_pb2.CreateOrderRequest -> CreateOrderRequest"
                );
            }
        }

        // Raw-section decode + re-assembly via `with_removed` preserves IDL facts too.
        let (rebuilt, _) = warm.with_removed(&[], &[]).expect("rebuilt from raw cache");
        assert!(rebuilt.select("OrderService::CreateOrder").is_ok());
        assert!(rebuilt.select("Money").is_ok());
    }

    #[test]
    fn graphql_cross_file_schema_links_and_root_operations() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "schema/base.graphql",
            concat!(
                "scalar DateTime\n",
                "interface Node { id: ID! }\n",
                "enum OrderStatus { PENDING PAID }\n",
                "type Order implements Node {\n",
                "  id: ID!\n",
                "  status: OrderStatus!\n",
                "  createdAt: DateTime!\n",
                "}\n",
                "type Invoice implements Node { id: ID! }\n",
                "union SearchResult = Order | Invoice\n",
            ),
        );
        write(
            "schema/ops.gql",
            concat!(
                "input OrderFilter { status: OrderStatus }\n",
                "input CreateOrderInput { note: String }\n",
                "type Query {\n",
                "  orders(filter: OrderFilter): [Order!]!\n",
                "}\n",
                "type Mutation {\n",
                "  createOrder(input: CreateOrderInput!): Order!\n",
                "}\n",
                "extend type Subscription {\n",
                "  orderUpdated(id: ID!): Order!\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let node_id = index.select("Node").unwrap();
        let order_id = index.select("Order").unwrap();
        let invoice_id = index.select("Invoice").unwrap();
        let union_id = index.select("SearchResult").unwrap();
        let filter_id = index.select("OrderFilter").unwrap();
        let input_id = index.select("CreateOrderInput").unwrap();
        let status_id = index.select("OrderStatus").unwrap();
        let dt_id = index.select("DateTime").unwrap();
        let q_orders = index.select("Query::orders").unwrap();
        let m_create = index.select("Mutation::createOrder").unwrap();
        let s_updated = index.select("Subscription::orderUpdated").unwrap();

        assert_eq!(index.definitions[q_orders].kind, "query");
        assert_eq!(index.definitions[m_create].kind, "mutation");
        assert_eq!(index.definitions[s_updated].kind, "subscription");

        let has_certain =
            |from: usize, to: usize| index.outgoing(from).any(|e| e.to == to && !e.inferred);
        assert!(has_certain(order_id, node_id));
        assert!(has_certain(order_id, status_id));
        assert!(has_certain(order_id, dt_id));
        assert!(has_certain(union_id, order_id));
        assert!(has_certain(union_id, invoice_id));
        assert!(has_certain(filter_id, status_id));
        assert!(has_certain(q_orders, filter_id));
        assert!(has_certain(q_orders, order_id));
        assert!(has_certain(m_create, input_id));
        assert!(has_certain(m_create, order_id));
        assert!(has_certain(s_updated, order_id));

        let path = index
            .path(m_create, node_id)
            .expect("Mutation::createOrder -> Order -> Node");
        assert_eq!(path.len(), 2);
        assert!(path.iter().all(|(e, _)| !e.inferred));
    }

    #[test]
    fn prisma_multi_file_models_relations_and_corrupt_idl_cache_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "prisma/schema.prisma",
            concat!(
                "datasource db { provider = \"postgresql\" }\n",
                "generator client { provider = \"prisma-client-js\" }\n",
                "model Order {\n",
                "  id         Int         @id @default(autoincrement())\n",
                "  customerId Int\n",
                "  customer   Customer    @relation(fields: [customerId], references: [id])\n",
                "  items      OrderItem[]\n",
                "  status     OrderStatus\n",
                "}\n",
                "model OrderItem {\n",
                "  id      Int   @id\n",
                "  orderId Int\n",
                "  order   Order @relation(fields: [orderId], references: [id])\n",
                "}\n",
            ),
        );
        write(
            "prisma/customer.prisma",
            concat!(
                "model Customer {\n",
                "  id      Int      @id\n",
                "  address Address?\n",
                "}\n",
                "type Address {\n",
                "  city String\n",
                "}\n",
                "enum OrderStatus { PENDING PAID }\n",
                "view ActiveOrder {\n",
                "  customer Customer\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let order_id = index.select("Order").unwrap();
        let customer_id = index.select("Customer").unwrap();
        let item_id = index.select("OrderItem").unwrap();
        let status_id = index.select("OrderStatus").unwrap();
        let address_id = index.select("Address").unwrap();
        let view_id = index.select("ActiveOrder").unwrap();

        assert_eq!(index.definitions[order_id].kind, "model");
        assert_eq!(index.definitions[status_id].kind, "enum");
        assert_eq!(index.definitions[address_id].kind, "type");
        assert_eq!(index.definitions[view_id].kind, "view");
        assert!(index.select("db").is_err());
        assert!(index.select("client").is_err());

        assert!(
            index
                .outgoing(order_id)
                .any(|e| e.to == customer_id && !e.inferred)
        );
        assert!(
            index
                .outgoing(order_id)
                .any(|e| e.to == item_id && !e.inferred)
        );
        assert!(
            index
                .outgoing(order_id)
                .any(|e| e.to == status_id && !e.inferred)
        );
        assert!(
            index
                .outgoing(view_id)
                .any(|e| e.to == customer_id && !e.inferred)
        );
        let path = index
            .path(order_id, address_id)
            .expect("Order -> Customer -> Address");
        assert_eq!(path.len(), 2);

        // Corrupt IDL reference owner must be guarded during assemble and rejected on binary decode.
        let mut corrupt = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        corrupt.files.insert(
            "bad.prisma".into(),
            Parsed {
                digest: "bad".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: None,
                idl: Some(idl_graph::IdlFacts {
                    language: IdlLanguage::Prisma,
                    lines: 1,
                    definitions: Vec::new(),
                    references: vec![polyglot::Reference {
                        qualifier: None,
                        target: None,
                        name: "Order".into(),
                        from: Some(999),
                        line: 1,
                        kind: Kind::Reference,
                    }],
                    imports: Vec::new(),
                    routes: Vec::new(),
                    channel_addresses: Vec::new(),
                }),
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &corrupt,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(assembled.edges.is_empty());
        let encoded = binary::encode(&corrupt, &BTreeMap::new(), &assembled);
        let sections = binary::split_sections(&encoded).unwrap();
        let err = binary::decode_raw_cache(sections.raw)
            .err()
            .expect("corrupt idl cache must be rejected");
        assert!(
            err.to_string().contains("invalid idl reference owner"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn sql_schema_relations_fks_views_triggers_migrations_and_related_tests() {
        if !Grammar::Sql.is_available() || !Grammar::Python.is_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "db/01_base.sql",
            concat!(
                "CREATE TYPE order_status AS ENUM ('pending', 'paid');\n",
                "CREATE TABLE customers (\n",
                "  id INT PRIMARY KEY\n",
                ");\n",
                "CREATE TABLE purchase_orders (\n",
                "  order_id INT PRIMARY KEY,\n",
                "  status order_status NOT NULL,\n",
                "  customer_id INT REFERENCES customers(id)\n",
                ");\n",
                "CREATE TABLE audit_log (\n",
                "  id INT PRIMARY KEY,\n",
                "  order_id INT\n",
                ");\n",
            ),
        );
        write(
            "db/02_relations.sql",
            concat!(
                "CREATE TABLE order_items (\n",
                "  item_id INT PRIMARY KEY,\n",
                "  order_id INT REFERENCES purchase_orders(order_id)\n",
                ");\n",
                "CREATE MATERIALIZED VIEW active_orders AS\n",
                "SELECT o.order_id, i.item_id\n",
                "FROM purchase_orders o\n",
                "JOIN order_items i ON i.order_id = o.order_id;\n",
                "CREATE FUNCTION audit_order_change() RETURNS TRIGGER AS $$\n",
                "BEGIN\n",
                "  INSERT INTO audit_log(order_id) VALUES (NEW.order_id);\n",
                "  RETURN NEW;\n",
                "END;\n",
                "$$ LANGUAGE plpgsql;\n",
                "CREATE TRIGGER trg_audit_orders\n",
                "AFTER INSERT ON purchase_orders\n",
                "FOR EACH ROW\n",
                "EXECUTE FUNCTION audit_order_change();\n",
            ),
        );
        write(
            "db/03_migration.sql",
            concat!(
                "ALTER TABLE IF EXISTS ONLY purchase_orders ADD COLUMN note TEXT;\n",
                "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_orders_note ON ONLY purchase_orders (note);\n",
            ),
        );
        write(
            "backend/repo.py",
            concat!(
                "def query_active_orders(db):\n",
                "    return db.execute('SELECT order_id FROM active_orders')\n",
            ),
        );
        write(
            "backend/test_repo.py",
            concat!(
                "from backend.repo import query_active_orders\n",
                "def test_query_active_orders():\n",
                "    assert query_active_orders(None) is not None\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let status_id = index.select("order_status").unwrap();
            let cust_id = index.select("customers").unwrap();
            let po_id = index.select("purchase_orders").unwrap();
            let items_id = index.select("order_items").unwrap();
            let view_id = index.select("active_orders").unwrap();
            let fn_id = index.select("audit_order_change").unwrap();
            let trg_id = index.select("trg_audit_orders").unwrap();
            let audit_id = index.select("audit_log").unwrap();
            let mig_id = index.select("db/03_migration.sql").unwrap();

            assert_eq!(index.definitions[status_id].kind, "enum", "{label}");
            assert_eq!(index.definitions[view_id].kind, "view", "{label}");
            assert_eq!(index.definitions[trg_id].kind, "trigger", "{label}");
            assert_eq!(index.definitions[fn_id].kind, "function", "{label}");

            assert!(
                index
                    .outgoing(po_id)
                    .any(|e| e.to == status_id && e.kind == Kind::Reference && !e.inferred),
                "{label}: purchase_orders -> order_status enum"
            );
            assert!(
                index
                    .outgoing(po_id)
                    .any(|e| e.to == cust_id && e.kind == Kind::Data && !e.inferred),
                "{label}: purchase_orders -> customers FK"
            );
            assert!(
                index
                    .outgoing(items_id)
                    .any(|e| e.to == po_id && e.kind == Kind::Data && !e.inferred),
                "{label}: order_items -> purchase_orders FK"
            );
            assert!(
                index
                    .outgoing(view_id)
                    .any(|e| e.to == po_id && e.kind == Kind::Data && !e.inferred),
                "{label}: active_orders view -> purchase_orders"
            );
            assert!(
                index
                    .outgoing(view_id)
                    .any(|e| e.to == items_id && e.kind == Kind::Data && !e.inferred),
                "{label}: active_orders view -> order_items"
            );
            assert!(
                index
                    .outgoing(trg_id)
                    .any(|e| e.to == po_id && e.kind == Kind::Data && !e.inferred),
                "{label}: trg_audit_orders -> purchase_orders"
            );
            assert!(
                index
                    .outgoing(trg_id)
                    .any(|e| e.to == fn_id && e.kind == Kind::Call && !e.inferred),
                "{label}: trg_audit_orders -> audit_order_change()"
            );
            assert!(
                index
                    .outgoing(fn_id)
                    .any(|e| e.to == audit_id && e.kind == Kind::Data && !e.inferred),
                "{label}: audit_order_change -> audit_log"
            );
            let mig_lines: Vec<usize> = index
                .outgoing(mig_id)
                .filter(|e| e.to == po_id && e.kind == Kind::Data && !e.inferred)
                .map(|e| e.location.start)
                .collect();
            assert_eq!(mig_lines, vec![1, 2], "{label}: ALTER TABLE + CREATE INDEX");

            // Test reachability walks through SQL enum -> base table -> view -> Python repo -> pytest!
            for seed in [po_id, status_id, cust_id] {
                let tests: Vec<&str> = index
                    .related_tests(seed, 8)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    tests
                        .iter()
                        .any(|t| t.ends_with("test_query_active_orders")),
                    "{label}: related_tests({}) missed test_query_active_orders: {tests:?}",
                    index.definitions[seed].qualified
                );
            }
        }
    }

    #[test]
    fn idl_cross_language_go_ts_resolvers_prisma_and_transitive_related_tests() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"idl_xlink\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "proto/common.proto",
            "syntax = \"proto3\";\nmessage Money { int64 nanos = 1; }\n",
        );
        write(
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"proto/common.proto\";\n",
                "message CreateOrderRequest { Money total = 1; }\n",
                "message Order { string id = 1; Money total = 2; }\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (Order);\n",
                "}\n",
            ),
        );
        write(
            "src/lib.rs",
            concat!(
                "pub fn submit_order(req: pb::CreateOrderRequest) -> pb::Order {\n",
                "    pb::OrderServiceClient::create_order(req)\n",
                "}\n",
                "#[test]\n",
                "fn test_submit_order() {\n",
                "    let _ = submit_order(todo!());\n",
                "}\n",
            ),
        );
        write(
            "schema/orders.graphql",
            concat!(
                "type Invoice { id: ID! }\n",
                "type Query { invoice(id: ID!): Invoice }\n",
            ),
        );
        write(
            "prisma/schema.prisma",
            concat!("model PurchaseOrder {\n", "  id Int @id\n", "}\n",),
        );
        write(
            "go/client.go",
            concat!(
                "package client\n",
                "import pb \"acme/gen/orders\"\n",
                "func SubmitGoOrder(client pb.OrderServiceClient, req *pb.CreateOrderRequest) {\n",
                "    client.CreateOrder(req)\n",
                "}\n",
            ),
        );
        write(
            "web/client.ts",
            concat!(
                "import { PrismaClient } from '@prisma/client';\n",
                "export function sendTsOrder(client: OrderServiceClient, req: CreateOrderRequest) {\n",
                "  return client.createOrder(req);\n",
                "}\n",
                "export function loadInvoice(resolver: QueryResolver, id: string) {\n",
                "  return resolver.invoice(id);\n",
                "}\n",
                "export function findPurchaseOrder(prisma: PrismaClient, id: number) {\n",
                "  return prisma.purchaseOrder.findUnique({ where: { id } });\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let money_id = index.select("Money").unwrap();
        let rpc_id = index.select("OrderService::CreateOrder").unwrap();
        let gql_query_id = index.select("Query::invoice").unwrap();
        let prisma_model_id = index.select("PurchaseOrder").unwrap();
        let rust_fn = index.select("submit_order").unwrap();

        // Rust snake_case tonic-style `create_order` resolves to `OrderService::CreateOrder`.
        assert!(
            index
                .outgoing(rust_fn)
                .any(|e| e.to == rpc_id && e.inferred),
            "Rust snake_case create_order should link to OrderService::CreateOrder"
        );
        // Multi-hop transitive related_tests from imported `common.proto::Money` reaches Rust test!
        let money_tests: Vec<&str> = index
            .related_tests(money_id, 8)
            .into_iter()
            .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
            .collect();
        assert!(
            money_tests.iter().any(|t| t.ends_with("test_submit_order")),
            "related_tests(Money) missed test_submit_order: {money_tests:?}"
        );

        if Grammar::Go.is_available() {
            let go_fn = index.select("SubmitGoOrder").unwrap();
            assert!(
                index.outgoing(go_fn).any(|e| e.to == rpc_id && e.inferred),
                "Go pb.OrderServiceClient.CreateOrder should link to OrderService::CreateOrder"
            );
        }
        if Grammar::TypeScript.is_available() {
            let ts_proto = index.select("sendTsOrder").unwrap();
            assert!(
                index
                    .outgoing(ts_proto)
                    .any(|e| e.to == rpc_id && e.inferred),
                "TS camelCase client.createOrder should link to OrderService::CreateOrder"
            );
            let ts_gql = index.select("loadInvoice").unwrap();
            assert!(
                index
                    .outgoing(ts_gql)
                    .any(|e| e.to == gql_query_id && e.inferred),
                "TS QueryResolver.invoice should link to Query::invoice"
            );
            let ts_prisma = index.select("findPurchaseOrder").unwrap();
            assert!(
                index
                    .outgoing(ts_prisma)
                    .any(|e| e.to == prisma_model_id && e.inferred),
                "TS prisma.purchaseOrder.findUnique should link to Prisma model PurchaseOrder"
            );
        }
    }

    #[test]
    fn openapi_and_swagger_cross_layer_routes_refs_safety_and_warm_cache() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"oa_xlink\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        // OpenAPI 3.0 shared schema file
        write(
            "api/common.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "components:\n",
                "  schemas:\n",
                "    Money:\n",
                "      type: object\n",
                "      properties:\n",
                "        amount:\n",
                "          type: integer\n",
            ),
        );
        // OpenAPI 3.0 primary spec with server prefix, internal + external $refs, and traversal decoy
        write(
            "api/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "servers:\n",
                "  - url: https://api.example.com/api/v1\n",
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
                "  /orders:\n",
                "    post:\n",
                "      requestBody:\n",
                "        content:\n",
                "          application/json:\n",
                "            schema:\n",
                "              $ref: '#/components/schemas/CreateOrderRequest'\n",
                "      responses:\n",
                "        '201':\n",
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
                "        traversal_attempt:\n",
                "          $ref: '../../../../etc/passwd#/components/schemas/Secret'\n",
                "        abs_attempt:\n",
                "          $ref: '/etc/passwd#/components/schemas/Secret'\n",
                "    CreateOrderRequest:\n",
                "      type: object\n",
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
            ),
        );
        // Swagger 2.0 JSON spec with basePath
        write(
            "api/swagger.json",
            r##"{
  "swagger": "2.0",
  "basePath": "/api/v2",
  "paths": {
    "/invoices/{invoiceId}": {
      "get": {
        "operationId": "getInvoiceV2",
        "responses": {
          "200": {
            "schema": { "$ref": "#/definitions/InvoiceV2" }
          }
        }
      }
    }
  },
  "definitions": {
    "InvoiceV2": {
      "type": "object"
    },
    "AmbiguousDto": {
      "type": "object"
    }
  }
}
"##,
        );
        // Ambiguity-safety check: two TS files define `AmbiguousDto`, so neither may falsely link.
        write(
            "web/dto_a.ts",
            "export interface AmbiguousDto { a: string; }\n",
        );
        write(
            "web/dto_b.ts",
            "export interface AmbiguousDto { b: string; }\n",
        );
        // Ordinary YAML/JSON files that MUST NOT be treated as OpenAPI
        write(
            "package.json",
            "{\"name\":\"web\",\"dependencies\":{\"openapi\":\"3.0.3\"}}\n",
        );
        write(
            "tsconfig.json",
            "{\n  // openapi: 3.0.3\n  \"compilerOptions\": {\"paths\": {\"@/*\": [\"src/*\"]}}\n}\n",
        );
        write(
            ".github/workflows/ci.yml",
            "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
        );
        write(
            "docker-compose.yml",
            "version: '3.8'\nservices:\n  web:\n    image: swaggerapi/swagger-ui\n",
        );
        write(
            "k8s/deploy.yaml",
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n",
        );
        // Rust Axum route handler implementing Swagger 2.0 endpoint + type matching schema
        write(
            "src/lib.rs",
            concat!(
                "pub struct InvoiceV2 { pub id: u64 }\n",
                "pub fn get_invoice_v2() -> InvoiceV2 { InvoiceV2 { id: 1 } }\n",
                "pub fn mount_routes() {\n",
                "    let _r = Router::new().route(\"/api/v2/invoices/:id\", get(get_invoice_v2));\n",
                "}\n",
                "#[test]\n",
                "fn test_get_invoice_v2() {\n",
                "    let _ = get_invoice_v2();\n",
                "}\n",
            ),
        );
        // Python FastAPI backend implementing OpenAPI 3.0 GET /api/v1/orders/{id}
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
            "backend/test_orders.py",
            concat!(
                "from backend.orders import get_order_handler\n\n",
                "def test_get_order_handler():\n",
                "    assert get_order_handler(\"1\")\n",
            ),
        );
        // TS Express backend implementing POST /api/v1/orders + frontend fetch calling GET /api/v1/orders/${id}
        write(
            "server/routes.ts",
            concat!(
                "export function createOrderHandler(req: any, res: any) {\n",
                "  return res.json(req.body);\n",
                "}\n",
                "router.post('/orders', createOrderHandler);\n",
                "app.use('/api/v1', router);\n",
            ),
        );
        write(
            "web/orders.ts",
            concat!(
                "export async function fetchOrder(id: string) {\n",
                "  return fetch(`/api/v1/orders/${id}`);\n",
                "}\n",
                "export async function submitOrder(payload: unknown) {\n",
                "  return fetch('/api/v1/orders', { method: 'POST', body: JSON.stringify(payload) });\n",
                "}\n",
            ),
        );
        write(
            "web/orders.test.ts",
            concat!(
                "import { fetchOrder } from './orders';\n",
                "it('fetches order', () => {\n",
                "  return fetchOrder('42');\n",
                "});\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            // Content-sniffed OpenAPI detection works on both cold and warm caches.
            assert_eq!(
                index.idl_language("api/openapi.yaml"),
                Some(IdlLanguage::OpenApi),
                "{label}"
            );
            assert_eq!(
                index.idl_language("api/common.yaml"),
                Some(IdlLanguage::OpenApi),
                "{label}"
            );
            assert_eq!(
                index.idl_language("api/swagger.json"),
                Some(IdlLanguage::OpenApi),
                "{label}"
            );
            // Normal YAML/JSON files are NEVER detected as OpenAPI or given definitions.
            for normal in [
                "package.json",
                "tsconfig.json",
                ".github/workflows/ci.yml",
                "docker-compose.yml",
                "k8s/deploy.yaml",
            ] {
                assert_eq!(index.idl_language(normal), None, "{label}: {normal}");
                assert!(
                    index
                        .at(&Location {
                            file: normal.to_owned(),
                            start: 1,
                            end: usize::MAX,
                        })
                        .is_empty(),
                    "{label}: {normal} must have no indexed definitions"
                );
            }

            let money_id = index.select("Money").unwrap();
            let order_id = index.select("Order").unwrap();
            let get_order_ep = index.select("getOrder").unwrap();
            let post_order_ep = index.select("POST /api/v1/orders").unwrap();
            let inv_ep = index.select("getInvoiceV2").unwrap();
            let inv_schema = index.select("api/swagger.json::InvoiceV2").unwrap();
            let oa_file = index.select("api/openapi.yaml").unwrap();
            let common_file = index.select("api/common.yaml").unwrap();

            // Intra-spec & external cross-file OpenAPI $ref edges are certain.
            assert!(
                index
                    .outgoing(oa_file)
                    .any(|e| e.to == common_file && e.kind == Kind::Import && !e.inferred),
                "{label}: openapi.yaml -> common.yaml import"
            );
            assert!(
                index
                    .outgoing(order_id)
                    .any(|e| e.to == money_id && e.kind == Kind::Reference && !e.inferred),
                "{label}: Order -> Money external $ref"
            );
            assert!(
                index
                    .outgoing(get_order_ep)
                    .any(|e| e.to == order_id && e.kind == Kind::Reference && !e.inferred),
                "{label}: getOrder -> Order internal $ref"
            );

            // Rust Axum route links to Swagger 2.0 endpoint, and Rust struct links to schema.
            let rust_handler = index.select("get_invoice_v2").unwrap();
            assert!(
                index
                    .outgoing(rust_handler)
                    .any(|e| e.to == inv_ep && e.kind == Kind::Route && e.inferred),
                "{label}: Rust Axum get_invoice_v2 -> Swagger getInvoiceV2"
            );
            let rust_struct = index.select("oa_xlink::InvoiceV2").unwrap();
            assert!(
                index
                    .outgoing(rust_struct)
                    .any(|e| e.to == inv_schema && e.kind == Kind::Reference && e.inferred),
                "{label}: Rust struct InvoiceV2 -> Swagger schema InvoiceV2"
            );
            let inv_tests: Vec<&str> = index
                .related_tests(inv_schema, 8)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                inv_tests.iter().any(|t| t.ends_with("test_get_invoice_v2")),
                "{label}: related_tests(InvoiceV2) missed test_get_invoice_v2: {inv_tests:?}"
            );

            if Grammar::Python.is_available() {
                let py_handler = index.select("get_order_handler").unwrap();
                assert!(
                    index
                        .outgoing(py_handler)
                        .any(|e| e.to == get_order_ep && e.kind == Kind::Route && e.inferred),
                    "{label}: FastAPI get_order_handler -> OpenAPI getOrder"
                );
                let money_tests: Vec<&str> = index
                    .related_tests(money_id, 8)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    money_tests
                        .iter()
                        .any(|t| t.ends_with("test_get_order_handler")),
                    "{label}: related_tests(Money) missed Python test: {money_tests:?}"
                );
            }

            if Grammar::TypeScript.is_available() {
                let ts_post = index.select("createOrderHandler").unwrap();
                let ts_fetch = index.select("fetchOrder").unwrap();
                let ts_submit = index.select("submitOrder").unwrap();
                assert!(
                    index
                        .outgoing(ts_post)
                        .any(|e| e.to == post_order_ep && e.kind == Kind::Route && e.inferred),
                    "{label}: Express createOrderHandler -> OpenAPI POST /api/v1/orders"
                );
                assert!(
                    index
                        .outgoing(ts_fetch)
                        .any(|e| e.to == get_order_ep && e.kind == Kind::Route && e.inferred),
                    "{label}: frontend fetchOrder -> OpenAPI getOrder"
                );
                assert!(
                    index
                        .outgoing(ts_submit)
                        .any(|e| e.to == post_order_ep && e.kind == Kind::Route && e.inferred),
                    "{label}: frontend submitOrder -> OpenAPI POST /api/v1/orders"
                );
                // Existing frontend -> backend route linking must remain intact!
                if Grammar::Python.is_available() {
                    let py_handler = index.select("get_order_handler").unwrap();
                    assert!(
                        index
                            .outgoing(ts_fetch)
                            .any(|e| e.to == py_handler && e.kind == Kind::Route && e.inferred),
                        "{label}: frontend fetchOrder -> backend get_order_handler must remain intact"
                    );
                }
                assert!(
                    index
                        .outgoing(ts_submit)
                        .any(|e| e.to == ts_post && e.kind == Kind::Route && e.inferred),
                    "{label}: frontend submitOrder -> Express createOrderHandler must remain intact"
                );
                let money_tests: Vec<&str> = index
                    .related_tests(money_id, 8)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    money_tests
                        .iter()
                        .any(|t| t.contains("orders.test.ts") && t.contains("fetches order")),
                    "{label}: related_tests(Money) missed TS test: {money_tests:?}"
                );
                // Ambiguous TS type definitions must NOT link to OpenAPI schema `AmbiguousDto`.
                let ambig_schema = index.select("api/swagger.json::AmbiguousDto").unwrap();
                assert!(
                    index.incoming(ambig_schema).next().is_none(),
                    "{label}: ambiguous AmbiguousDto must have zero incoming links"
                );
            }
        }

        // Corrupt OpenAPI route handler bounds check in binary cache decoder.
        let mut corrupt = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        corrupt.files.insert(
            "bad.yaml".into(),
            Parsed {
                digest: "bad".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: None,
                idl: Some(idl_graph::IdlFacts {
                    language: IdlLanguage::OpenApi,
                    lines: 1,
                    definitions: Vec::new(),
                    references: Vec::new(),
                    imports: Vec::new(),
                    routes: vec![polyglot::Route {
                        method: Some(HttpMethod::Get),
                        path: "/boom".into(),
                        handler: 99,
                    }],
                    channel_addresses: Vec::new(),
                }),
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &corrupt,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(!assembled.by_name.contains_key("/boom"));
        let enc = binary::encode(&corrupt, &BTreeMap::new(), &assembled);
        let sec = binary::split_sections(&enc).unwrap();
        let err = binary::decode_raw_cache(sec.raw)
            .err()
            .expect("corrupt idl route handler must fail decode");
        assert!(
            err.to_string().contains("invalid idl route handler"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn rust_local_trait_dispatch_resolves_dyn_impl_generic_supertraits_and_tests() {
        let (_dir, ws) = make_workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"dispatch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                r#"pub trait Base {
    fn base_op(&self) -> u32;
}

pub trait Scanner: Base {
    fn scan(&self) -> u32;
    fn describe(&self) -> u32 {
        self.scan() + self.base_op()
    }
}

pub trait Reporter {
    fn report(&self) -> u32;
}

pub trait UnusedLocalTrait {
    fn never_called(&self) -> u32;
}

pub struct Worker;

impl Worker {
    fn scan_detail(&self) -> u32 {
        42
    }

    fn base_detail(&self) -> u32 {
        7
    }
}

impl Base for Worker {
    fn base_op(&self) -> u32 {
        self.base_detail()
    }
}

impl Scanner for Worker {
    fn scan(&self) -> u32 {
        self.scan_detail()
    }
}

impl Reporter for Worker {
    fn report(&self) -> u32 {
        1
    }
}

impl UnusedLocalTrait for Worker {
    fn never_called(&self) -> u32 {
        0
    }
}

pub struct Holder<T: Scanner> {
    pub inner: T,
}

impl<T: Scanner> Holder<T> {
    pub fn run_field(&self) -> u32 {
        self.inner.scan()
    }

    pub fn run_param(&self, extra: &T) -> u32 {
        extra.scan()
    }
}

pub fn via_dyn(s: &dyn Scanner) -> u32 {
    s.scan() + s.base_op()
}

pub fn via_box_dyn(s: Box<dyn Scanner + Send>) -> u32 {
    s.scan()
}

pub fn via_arc_dyn(s: std::sync::Arc<dyn Scanner + Send + Sync>) -> u32 {
    s.scan()
}

pub fn via_impl_trait(s: impl Scanner + Reporter) -> u32 {
    s.scan() + s.report()
}

pub fn via_generic<T: Send + Scanner>(s: &T) -> u32 {
    s.scan()
}

pub fn via_where<T>(s: &T) -> u32
where
    T: Scanner + Reporter,
{
    s.scan() + s.report()
}

pub fn via_default(w: &Worker) -> u32 {
    w.describe()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dyn_dispatch() {
        let w = Worker;
        assert_eq!(via_dyn(&w), 49);
    }

    #[test]
    fn test_generic_dispatch() {
        let w = Worker;
        assert_eq!(via_where(&w), 43);
    }

    #[test]
    fn test_default_method() {
        let w = Worker;
        assert_eq!(via_default(&w), 49);
    }
}
"#,
            ),
        ]);

        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();
        assert_eq!(
            warm.refresh.parsed, 0,
            "second open must hit warm fast path"
        );

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let method_edges = |caller_name: &str| -> Vec<(String, bool)> {
                let caller = index.select(caller_name).unwrap();
                index
                    .outgoing(caller)
                    .filter(|e| e.kind == Kind::Method)
                    .map(|e| (index.definitions[e.to].qualified.clone(), e.inferred))
                    .collect()
            };

            // Every trait-dispatch receiver resolves to the local trait method as CERTAIN (`inferred == false`).
            for (caller, expected) in [
                ("via_dyn", "dispatch::Scanner::scan"),
                ("via_dyn", "dispatch::Base::base_op"),
                ("via_box_dyn", "dispatch::Scanner::scan"),
                ("via_arc_dyn", "dispatch::Scanner::scan"),
                ("via_impl_trait", "dispatch::Scanner::scan"),
                ("via_impl_trait", "dispatch::Reporter::report"),
                ("via_generic", "dispatch::Scanner::scan"),
                ("via_where", "dispatch::Scanner::scan"),
                ("via_where", "dispatch::Reporter::report"),
                ("Holder::run_field", "dispatch::Scanner::scan"),
                ("Holder::run_param", "dispatch::Scanner::scan"),
                ("via_default", "dispatch::Scanner::describe"),
            ] {
                let edges = method_edges(caller);
                assert!(
                    edges.iter().any(|(to, inf)| to == expected && !inf),
                    "{label}: {caller} missed certain call to {expected}: {edges:?}"
                );
            }

            // Trait method links to concrete impl method as possible (`inferred == true`).
            let scan_edges = method_edges("dispatch::Scanner::scan");
            assert!(
                scan_edges
                    .iter()
                    .any(|(to, inf)| to == "dispatch::Worker::scan" && *inf),
                "{label}: Scanner::scan must link to Worker::scan: {scan_edges:?}"
            );

            // Private helpers inside `impl Scanner for Worker` and `impl Base for Worker`
            // trace backward through trait dispatch to the tests!
            let scan_detail = index.select("Worker::scan_detail").unwrap();
            let scan_tests: Vec<String> = index
                .related_tests(scan_detail, 16)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.clone())
                .collect();
            for expected_test in [
                "dispatch::tests::test_dyn_dispatch",
                "dispatch::tests::test_generic_dispatch",
                "dispatch::tests::test_default_method",
            ] {
                assert!(
                    scan_tests.iter().any(|t| t == expected_test),
                    "{label}: Worker::scan_detail missed {expected_test}: {scan_tests:?}"
                );
            }

            let base_detail = index.select("Worker::base_detail").unwrap();
            let base_tests: Vec<String> = index
                .related_tests(base_detail, 16)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.clone())
                .collect();
            assert!(
                base_tests
                    .iter()
                    .any(|t| t == "dispatch::tests::test_dyn_dispatch"),
                "{label}: Worker::base_detail missed supertrait caller test_dyn_dispatch: {base_tests:?}"
            );

            // SOUNDNESS: An unused LOCAL trait impl on the SAME tested struct `Worker`
            // is NOT bridged via `Worker` and must report 0 reachable tests!
            let unused_local = index.select("Worker::never_called").unwrap();
            assert!(
                index.related_tests(unused_local, 16).is_empty(),
                "{label}: unused local trait impl must have 0 reachable tests"
            );
        }
    }

    #[test]
    fn rust_external_trait_impl_reaches_tests_without_falsely_bridging_inherent_or_untested_types()
    {
        let (_dir, ws) = make_workspace(&[
            (
                "Cargo.toml",
                "[package]\nname = \"exttrait\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                r#"use std::fmt;

pub struct Report {
    pub count: usize,
}

impl Report {
    pub fn new(count: usize) -> Self {
        Self { count }
    }

    fn format_detail(&self) -> usize {
        self.count * 2
    }

    // Inherent dead method on the SAME tested struct: must NEVER be bridged via `Report`!
    pub fn dead_helper(&self) -> usize {
        999
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.format_detail())
    }
}

pub struct Rows {
    items: Vec<u32>,
}

impl Rows {
    pub fn from_vec(items: Vec<u32>) -> Self {
        Self { items }
    }

    fn pop_item(&mut self) -> Option<u32> {
        self.items.pop()
    }
}

impl Iterator for Rows {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        self.pop_item()
    }
}

// Mirrors `syn::visit::Visit` for `Extractor`: multi-hop helper chain inside an
// external-crate trait impl invoked dynamically by `external_visitor::walk(&mut v)`.
pub struct MyAstVisitor {
    pub hits: usize,
}

impl MyAstVisitor {
    fn leaf_step(&mut self) {
        self.hits += 1;
    }

    fn resolve_step(&mut self) {
        self.leaf_step();
    }

    fn bind_step(&mut self) {
        self.resolve_step();
    }
}

impl external_visitor::Visitor for MyAstVisitor {
    fn visit_node(&mut self) {
        self.bind_step();
    }
}

pub fn parse_ast() -> usize {
    let mut visitor = MyAstVisitor { hits: 0 };
    external_visitor::walk(&mut visitor);
    visitor.hits
}

// Untested struct with external trait impl: must STILL report 0 reachable tests!
pub struct NeverTested {
    pub code: u32,
}

impl NeverTested {
    fn unused_fmt_detail(&self) -> u32 {
        self.code
    }
}

impl fmt::Display for NeverTested {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.unused_fmt_detail())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_display_report() {
        let r = Report::new(3);
        assert_eq!(format!("{r}"), "6");
    }

    #[test]
    fn test_iter_rows() {
        let rows = Rows::from_vec(vec![1, 2]);
        assert_eq!(rows.count(), 2);
    }

    #[test]
    fn test_parse_ast() {
        let _ = parse_ast();
    }
}
"#,
            ),
        ]);

        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();
        assert_eq!(
            warm.refresh.parsed, 0,
            "second open must hit warm fast path"
        );
        assert_eq!(cold.external_trait_impls, warm.external_trait_impls);

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let related = |sym: &str| -> Vec<(String, bool)> {
                let id = index.select(sym).unwrap();
                index
                    .related_tests(id, 16)
                    .into_iter()
                    .map(|(tid, _, inf)| (index.definitions[tid].qualified.clone(), inf))
                    .collect()
            };

            // 1. Display impl + helper called ONLY inside Display::fmt reach `test_display_report`.
            for sym in ["Report::fmt", "Report::format_detail"] {
                let hits = related(sym);
                assert!(
                    hits.iter()
                        .any(|(t, inf)| t == "exttrait::tests::test_display_report" && *inf),
                    "{label}: {sym} missed test_display_report: {hits:?}"
                );
            }

            // 2. Iterator impl + helper called ONLY inside Iterator::next reach `test_iter_rows`.
            for sym in ["Rows::next", "Rows::pop_item"] {
                let hits = related(sym);
                assert!(
                    hits.iter()
                        .any(|(t, inf)| t == "exttrait::tests::test_iter_rows" && *inf),
                    "{label}: {sym} missed test_iter_rows: {hits:?}"
                );
            }

            // 3. External Visitor impl + 3-hop helper chain reach `test_parse_ast`.
            for sym in ["MyAstVisitor::visit_node", "MyAstVisitor::leaf_step"] {
                let hits = related(sym);
                assert!(
                    hits.iter()
                        .any(|(t, inf)| t == "exttrait::tests::test_parse_ast" && *inf),
                    "{label}: {sym} missed test_parse_ast: {hits:?}"
                );
            }

            // 4. NEGATIVE SOUNDNESS: untested inherent method on tested `Report` has 0 tests!
            let dead = related("Report::dead_helper");
            assert!(
                dead.is_empty(),
                "{label}: inherent dead_helper on tested Report must NOT be bridged: {dead:?}"
            );

            // 5. NEGATIVE SOUNDNESS: external trait impl on untested `NeverTested` has 0 tests!
            for sym in ["NeverTested::fmt", "NeverTested::unused_fmt_detail"] {
                let hits = related(sym);
                assert!(
                    hits.is_empty(),
                    "{label}: untested NeverTested::{sym} must have 0 reachable tests: {hits:?}"
                );
            }
        }
    }

    #[test]
    fn corrupt_trait_impl_and_supertrait_indices_are_rejected_on_decode() {
        let mut corrupt_impl = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        corrupt_impl.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "t1".into(),
                syntax: Syntax {
                    trait_impls: vec![rust_syntax::TraitImpl {
                        module: Vec::new(),
                        from: None,
                        trait_path: vec!["Display".into()],
                        target_path: vec!["Foo".into()],
                        methods: vec![99],
                    }],
                    ..Syntax::default()
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &corrupt_impl,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let enc = binary::encode(&corrupt_impl, &BTreeMap::new(), &assembled);
        let sec = binary::split_sections(&enc).unwrap();
        let err = binary::decode_raw_cache(sec.raw)
            .err()
            .expect("corrupt trait impl method index must fail decode");
        assert!(
            err.to_string().contains("invalid trait impl method"),
            "unexpected error: {err:#}"
        );

        let mut corrupt_super = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        corrupt_super.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "t2".into(),
                syntax: Syntax {
                    trait_supertraits: vec![rust_syntax::TraitSupertrait {
                        trait_symbol: 77,
                        supertrait_path: vec!["Base".into()],
                    }],
                    ..Syntax::default()
                },
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &corrupt_super,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let enc = binary::encode(&corrupt_super, &BTreeMap::new(), &assembled);
        let sec = binary::split_sections(&enc).unwrap();
        let err = binary::decode_raw_cache(sec.raw)
            .err()
            .expect("corrupt trait supertrait index must fail decode");
        assert!(
            err.to_string().contains("invalid trait supertrait symbol"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn asyncapi_2x_and_3x_graph_refs_cycles_cross_language_tests_and_warm_cache() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"ev_xlink\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        // Shared AsyncAPI 2.6 schemas/messages + circular $ref to cycle.yaml
        write(
            "events/common.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "components:\n",
                "  messages:\n",
                "    AuditEvent:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/Money'\n",
                "  schemas:\n",
                "    Money:\n",
                "      type: object\n",
                "      properties:\n",
                "        amount:\n",
                "          type: integer\n",
                "    CycleA:\n",
                "      $ref: './cycle.yaml#/components/schemas/CycleB'\n",
            ),
        );
        write(
            "events/cycle.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "components:\n",
                "  schemas:\n",
                "    CycleB:\n",
                "      $ref: './common.yaml#/components/schemas/CycleA'\n",
            ),
        );
        // AsyncAPI 2.6 YAML spec with channels, operations, same-name message/schema, traversal decoys
        write(
            "events/orders.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "info:\n",
                "  title: Order Events\n",
                "  version: 1.0.0\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      operationId: publishOrderCreated\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "    subscribe:\n",
                "      operationId: onOrderCreated\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "  billing/{tenant}/invoices:\n",
                "    publish:\n",
                "      operationId: publishInvoice\n",
                "      message:\n",
                "        $ref: './common.yaml#/components/messages/AuditEvent'\n",
                "components:\n",
                "  messages:\n",
                "    OrderCreated:\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/OrderCreated'\n",
                "  schemas:\n",
                "    OrderCreated:\n",
                "      type: object\n",
                "      properties:\n",
                "        total:\n",
                "          $ref: './common.yaml#/components/schemas/Money'\n",
                "        traversal_attempt:\n",
                "          $ref: '../../../../etc/passwd#/components/schemas/Secret'\n",
                "        abs_attempt:\n",
                "          $ref: '/etc/passwd#/components/schemas/Secret'\n",
            ),
        );
        // AsyncAPI 3.0 JSON spec with channels, addresses, operations, components, and ambiguous DTO
        write(
            "events/users.json",
            r##"{
  "asyncapi": "3.0.0",
  "info": { "title": "User Events", "version": "1.0.0" },
  "channels": {
    "userSignedup": {
      "address": "user/signedup",
      "messages": {
        "userSignedUp": { "$ref": "#/components/messages/UserSignedUp" }
      }
    }
  },
  "operations": {
    "sendUserSignedup": {
      "action": "send",
      "channel": { "$ref": "#/channels/userSignedup" },
      "messages": [
        { "$ref": "#/channels/userSignedup/messages/userSignedUp" }
      ]
    }
  },
  "components": {
    "messages": {
      "UserSignedUp": {
        "payload": { "$ref": "#/components/schemas/UserSignedUpPayload" }
      }
    },
    "schemas": {
      "UserSignedUpPayload": {
        "type": "object",
        "properties": {
          "credit": { "$ref": "./common.yaml#/components/schemas/Money" }
        }
      },
      "AmbiguousEventDto": {
        "type": "object"
      }
    }
  }
}
"##,
        );
        // Normal YAML/JSON/OpenAPI files MUST NOT be misclassified as AsyncAPI.
        write(
            "api/openapi.yaml",
            "openapi: 3.0.3\npaths:\n  /ping:\n    get:\n      operationId: pingApi\n",
        );
        write(
            "package.json",
            "{\"name\":\"events-web\",\"dependencies\":{\"asyncapi\":\"3.0.0\"}}\n",
        );
        write(
            "tsconfig.json",
            "{\n  // asyncapi: 3.0.0\n  \"compilerOptions\": {\"strict\": true}\n}\n",
        );
        write(
            ".github/workflows/ci.yml",
            "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
        );
        write(
            "docker-compose.yml",
            "version: '3.8'\nservices:\n  broker:\n    image: asyncapi/cli\n",
        );
        write(
            "k8s/deploy.yaml",
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: broker\n",
        );
        // Rust publisher, topic constant, schema struct, and tests
        write(
            "src/lib.rs",
            concat!(
                "pub const ORDERS_CREATED: &str = \"orders.created\";\n",
                "pub struct UserSignedUpPayload { pub id: u64 }\n",
                "pub fn publish_order_created() -> &'static str {\n",
                "    ORDERS_CREATED\n",
                "}\n",
                "pub fn record_signup(p: UserSignedUpPayload) -> u64 { p.id }\n",
                "#[test]\n",
                "fn test_publish_order_created() {\n",
                "    assert_eq!(publish_order_created(), ORDERS_CREATED);\n",
                "}\n",
                "#[test]\n",
                "fn test_record_signup() {\n",
                "    assert_eq!(record_signup(UserSignedUpPayload { id: 7 }), 7);\n",
                "}\n",
            ),
        );
        // TypeScript producer + ambiguous DTOs + test
        write(
            "web/dto_a.ts",
            "export interface AmbiguousEventDto { a: string; }\n",
        );
        write(
            "web/dto_b.ts",
            "export interface AmbiguousEventDto { b: string; }\n",
        );
        write(
            "web/events.ts",
            concat!(
                "export function sendUserSignedup(userId: string) {\n",
                "  return { userId };\n",
                "}\n",
            ),
        );
        write(
            "web/events.test.ts",
            concat!(
                "import { sendUserSignedup } from './events';\n",
                "it('sends signup event', () => {\n",
                "  return sendUserSignedup('42');\n",
                "});\n",
            ),
        );
        // Python consumer + test
        write(
            "worker/consumer.py",
            concat!("def on_order_created(event):\n", "    return event\n",),
        );
        write(
            "worker/test_consumer.py",
            concat!(
                "from worker.consumer import on_order_created\n\n",
                "def test_on_order_created():\n",
                "    assert on_order_created({})\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            for spec in [
                "events/common.yaml",
                "events/cycle.yaml",
                "events/orders.yaml",
                "events/users.json",
            ] {
                assert_eq!(
                    index.idl_language(spec),
                    Some(IdlLanguage::AsyncApi),
                    "{label}: {spec}"
                );
            }
            assert_eq!(
                index.idl_language("api/openapi.yaml"),
                Some(IdlLanguage::OpenApi),
                "{label}: OpenAPI must stay OpenAPI"
            );
            for normal in [
                "package.json",
                "tsconfig.json",
                ".github/workflows/ci.yml",
                "docker-compose.yml",
                "k8s/deploy.yaml",
            ] {
                assert_eq!(index.idl_language(normal), None, "{label}: {normal}");
                assert!(
                    index
                        .at(&Location {
                            file: normal.to_owned(),
                            start: 1,
                            end: usize::MAX,
                        })
                        .is_empty(),
                    "{label}: {normal} must have no indexed definitions"
                );
            }

            let money_id = index.select("Money").unwrap();
            let ch_orders = index.select("orders.created").unwrap();
            let op_pub = index.select("publishOrderCreated").unwrap();
            let op_sub = index.select("onOrderCreated").unwrap();
            let ch_user = index.select("userSignedup").unwrap();
            let ch_user_by_addr = index.select("user/signedup").unwrap();
            assert_eq!(ch_user, ch_user_by_addr, "{label}: address lookup");
            let op_send_user = index.select("events/users.json::sendUserSignedup").unwrap();
            let msg_user = index.select("UserSignedUp").unwrap();
            let schema_user = index
                .select("events/users.json::UserSignedUpPayload")
                .unwrap();
            let orders_file = index.select("events/orders.yaml").unwrap();
            let common_file = index.select("events/common.yaml").unwrap();
            let cycle_file = index.select("events/cycle.yaml").unwrap();
            let cycle_a = index.select("CycleA").unwrap();
            let cycle_b = index.select("CycleB").unwrap();

            // Certain imports & cross-file / intra-spec `$ref` edges.
            assert!(
                index
                    .outgoing(orders_file)
                    .any(|e| e.to == common_file && e.kind == Kind::Import && !e.inferred),
                "{label}: orders.yaml -> common.yaml import"
            );
            // Circular AsyncAPI `$ref` cycle preserved cleanly.
            assert!(
                index
                    .outgoing(common_file)
                    .any(|e| e.to == cycle_file && e.kind == Kind::Import && !e.inferred)
                    && index
                        .outgoing(cycle_file)
                        .any(|e| e.to == common_file && e.kind == Kind::Import && !e.inferred),
                "{label}: circular AsyncAPI import cycle"
            );
            assert!(
                index
                    .outgoing(cycle_a)
                    .any(|e| e.to == cycle_b && !e.inferred)
                    && index
                        .outgoing(cycle_b)
                        .any(|e| e.to == cycle_a && !e.inferred),
                "{label}: circular AsyncAPI schema $ref cycle"
            );
            assert!(
                index.related_tests(cycle_a, 8).is_empty(),
                "{label}: cycle terminates"
            );

            // AsyncAPI 2.x operation -> channel and 3.x operation -> channel & message -> schema -> Money.
            assert!(
                index
                    .outgoing(op_pub)
                    .any(|e| e.to == ch_orders && !e.inferred),
                "{label}: publishOrderCreated -> orders.created"
            );
            assert!(
                index
                    .outgoing(op_send_user)
                    .any(|e| e.to == ch_user && !e.inferred),
                "{label}: sendUserSignedup -> userSignedup"
            );
            assert!(
                index
                    .outgoing(op_send_user)
                    .any(|e| e.to == msg_user && !e.inferred),
                "{label}: sendUserSignedup -> UserSignedUp"
            );
            assert!(
                index
                    .outgoing(msg_user)
                    .any(|e| e.to == schema_user && !e.inferred),
                "{label}: UserSignedUp -> UserSignedUpPayload"
            );
            assert!(
                index
                    .outgoing(schema_user)
                    .any(|e| e.to == money_id && !e.inferred),
                "{label}: UserSignedUpPayload -> Money"
            );

            // Rust cross-language links + related_tests traversal.
            let rust_const = index.select("ORDERS_CREATED").unwrap();
            let rust_pub = index.select("publish_order_created").unwrap();
            let rust_struct = index.select("ev_xlink::UserSignedUpPayload").unwrap();
            assert!(
                index
                    .outgoing(rust_const)
                    .any(|e| e.to == ch_orders && e.inferred),
                "{label}: ORDERS_CREATED -> orders.created"
            );
            assert!(
                index
                    .outgoing(rust_pub)
                    .any(|e| e.to == op_pub && e.inferred),
                "{label}: publish_order_created -> publishOrderCreated"
            );
            assert!(
                index
                    .outgoing(rust_struct)
                    .any(|e| e.to == schema_user && e.inferred),
                "{label}: Rust UserSignedUpPayload -> AsyncAPI schema"
            );

            let money_tests: Vec<&str> = index
                .related_tests(money_id, 16)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                money_tests
                    .iter()
                    .any(|t| t.ends_with("test_publish_order_created")),
                "{label}: related_tests(Money) missed Rust publish test: {money_tests:?}"
            );
            assert!(
                money_tests
                    .iter()
                    .any(|t| t.ends_with("test_record_signup")),
                "{label}: related_tests(Money) missed Rust signup test: {money_tests:?}"
            );
            let ch_tests: Vec<&str> = index
                .related_tests(ch_orders, 8)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                ch_tests
                    .iter()
                    .any(|t| t.ends_with("test_publish_order_created")),
                "{label}: related_tests(orders.created) missed Rust test: {ch_tests:?}"
            );

            if Grammar::Python.is_available() {
                let py_fn = index.select("on_order_created").unwrap();
                assert!(
                    index.outgoing(py_fn).any(|e| e.to == op_sub && e.inferred),
                    "{label}: Python on_order_created -> AsyncAPI onOrderCreated"
                );
                assert!(
                    money_tests
                        .iter()
                        .any(|t| t.ends_with("test_on_order_created")),
                    "{label}: related_tests(Money) missed Python test: {money_tests:?}"
                );
            }

            if Grammar::TypeScript.is_available() {
                let ts_fn = index.select("web/events.ts::sendUserSignedup").unwrap();
                assert!(
                    index
                        .outgoing(ts_fn)
                        .any(|e| e.to == op_send_user && e.inferred),
                    "{label}: TS sendUserSignedup -> AsyncAPI sendUserSignedup"
                );
                assert!(
                    money_tests
                        .iter()
                        .any(|t| t.contains("events.test.ts") && t.contains("sends signup event")),
                    "{label}: related_tests(Money) missed TS test: {money_tests:?}"
                );
                // Ambiguous TS DTO must have ZERO incoming links to AsyncAPI schema.
                let ambig_schema = index
                    .select("events/users.json::AmbiguousEventDto")
                    .unwrap();
                assert!(
                    index.incoming(ambig_schema).next().is_none(),
                    "{label}: ambiguous AmbiguousEventDto must not link"
                );
            }
        }

        // Corrupt channel_addresses owner bounds check in binary cache decoder.
        let mut corrupt = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        corrupt.files.insert(
            "bad-async.yaml".into(),
            Parsed {
                digest: "bad-async".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: None,
                helm: None,
                idl: Some(idl_graph::IdlFacts {
                    language: IdlLanguage::AsyncApi,
                    lines: 1,
                    definitions: Vec::new(),
                    references: Vec::new(),
                    imports: Vec::new(),
                    routes: Vec::new(),
                    channel_addresses: vec![(42, "orders.created".into())],
                }),
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let (assembled, _) = Index::assemble(
            &corrupt,
            &BTreeMap::new(),
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        assert!(!assembled.by_name.contains_key("orders.created"));
        let enc = binary::encode(&corrupt, &BTreeMap::new(), &assembled);
        let sec = binary::split_sections(&enc).unwrap();
        let err = binary::decode_raw_cache(sec.raw)
            .err()
            .expect("corrupt idl channel address owner must fail decode");
        assert!(
            err.to_string()
                .contains("invalid idl channel address owner"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn graphql_federation_cross_file_extend_and_protobuf_oneof_stream_index() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"idl_depth\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        // Federated GraphQL subgraphs
        write(
            "schema/users.graphql",
            concat!(
                "interface Node { id: ID! }\n",
                "type User implements Node @key(fields: \"id\") {\n",
                "  id: ID!\n",
                "  email: String!\n",
                "}\n",
                "input OrderFilter { active: Boolean }\n",
                "type Query {\n",
                "  user(id: ID!): User\n",
                "}\n",
            ),
        );
        write(
            "schema/orders.graphql",
            concat!(
                "extend schema @link(url: \"https://specs.apollo.dev/federation/v2.0\", import: [\"@key\", \"@external\"])\n",
                "type Money { amount: Int! }\n",
                "type Shipment { code: String! }\n",
                "type AuditInfo { actor: String! }\n",
                "enum CurrencyCode { USD EUR }\n",
                "type Order @key(fields: \"id\") {\n",
                "  id: ID!\n",
                "  total: Money!\n",
                "}\n",
                "extend type Order {\n",
                "  shipment: Shipment!\n",
                "}\n",
                "extend type User @key(fields: \"id\") {\n",
                "  id: ID! @external\n",
                "  orders(filter: OrderFilter): [Order!]!\n",
                "}\n",
                "extend interface Node {\n",
                "  audit: AuditInfo!\n",
                "}\n",
                "extend input OrderFilter {\n",
                "  currency: CurrencyCode\n",
                "}\n",
                "extend type Query {\n",
                "  orderById(id: ID!): Order\n",
                "}\n",
                "extend type Mutation {\n",
                "  cancelOrder(id: ID!): Order\n",
                "}\n",
            ),
        );
        // Protobuf import public + import weak + oneof + stream RPC
        write(
            "proto/leaf.proto",
            "syntax = \"proto3\";\nmessage CardPayload { string last4 = 1; }\n",
        );
        write(
            "proto/weak_only.proto",
            "syntax = \"proto3\";\nmessage WeakOnlyType { string tag = 1; }\n",
        );
        write(
            "proto/reexport.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import public \"leaf.proto\";\n",
                "import weak \"weak_only.proto\";\n",
                "message WatchReq { string filter = 1; }\n",
            ),
        );
        write(
            "proto/stream_api.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"reexport.proto\";\n",
                "service BillingStream {\n",
                "  rpc Watch(stream WatchReq) returns (stream PaymentEvent);\n",
                "}\n",
                "message PaymentEvent {\n",
                "  oneof method {\n",
                "    CardPayload card = 1;\n",
                "  }\n",
                "}\n",
            ),
        );
        // Rust resolver exercising Query::user so federated Money -> Order -> User -> Query::user reaches test!
        write(
            "src/lib.rs",
            concat!(
                "pub fn fetch_user() {\n",
                "    QueryResolvers::user();\n",
                "}\n",
                "#[test]\n",
                "fn test_fetch_user() {\n",
                "    fetch_user();\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let has_certain =
            |from: usize, to: usize| index.outgoing(from).any(|e| e.to == to && !e.inferred);

        // GraphQL Federation assertions
        let user_id = index.select("User").unwrap();
        let order_id = index.select("Order").unwrap();
        let money_id = index.select("Money").unwrap();
        let shipment_id = index.select("Shipment").unwrap();
        let node_id = index.select("Node").unwrap();
        let audit_id = index.select("AuditInfo").unwrap();
        let filter_id = index.select("OrderFilter").unwrap();
        let currency_id = index.select("CurrencyCode").unwrap();
        let q_order = index.select("Query::orderById").unwrap();
        let m_cancel = index.select("Mutation::cancelOrder").unwrap();

        assert!(has_certain(order_id, money_id));
        assert!(has_certain(order_id, shipment_id));
        assert!(has_certain(user_id, order_id));
        assert!(has_certain(user_id, filter_id));
        assert!(has_certain(node_id, audit_id));
        assert!(has_certain(filter_id, currency_id));
        assert!(has_certain(q_order, order_id));
        assert!(has_certain(m_cancel, order_id));

        // Federated reverse-BFS reaches Rust test from Money <- Order <- User <- Query::user!
        let money_tests: Vec<&str> = index
            .related_tests(money_id, 12)
            .into_iter()
            .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
            .collect();
        assert!(
            money_tests.iter().any(|t| t.ends_with("test_fetch_user")),
            "federated Money should reach test_fetch_user: {money_tests:?}"
        );

        // Protobuf import public + oneof + stream RPC assertions
        let rpc_watch = index.select("BillingStream::Watch").unwrap();
        let watch_req = index.select("WatchReq").unwrap();
        let payment_ev = index.select("PaymentEvent").unwrap();
        let card_payload = index.select("CardPayload").unwrap();
        assert!(has_certain(rpc_watch, watch_req));
        assert!(has_certain(rpc_watch, payment_ev));
        assert!(has_certain(payment_ev, card_payload));
    }

    #[test]
    fn zig_relative_import_resolves_cross_file_calls() {
        if !Grammar::Zig.is_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "src/orders.zig",
            "pub fn create_zig_order() u32 {\n    return 42;\n}\n",
        );
        write(
            "src/main.zig",
            concat!(
                "const orders = @import(\"./orders.zig\");\n",
                "pub fn run_order() u32 {\n",
                "    return orders.create_zig_order();\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let main_file = index.select("src/main.zig").unwrap();
            let orders_file = index.select("src/orders.zig").unwrap();
            let run_fn = index.select("run_order").unwrap();
            let create_fn = index.select("create_zig_order").unwrap();

            assert!(
                index
                    .outgoing(main_file)
                    .any(|e| e.to == orders_file && e.kind == Kind::Import && !e.inferred),
                "{label}: Zig @import(\"./orders.zig\") must resolve to src/orders.zig"
            );
            assert!(
                index
                    .outgoing(run_fn)
                    .any(|e| e.to == create_fn && e.kind == Kind::Call && !e.inferred),
                "{label}: orders.create_zig_order() must resolve cleanly across files"
            );
        }
    }

    #[test]
    fn cpp_and_c_header_to_impl_bridging_with_namespaces_transitivity_and_cache_parity() {
        if !Grammar::Cpp.is_available() || !Grammar::C.is_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        // Direct C++ header <-> impl pair + caller.
        write(
            "cpp/order.hpp",
            concat!(
                "#pragma once\n",
                "class OrderService {\n",
                "public:\n",
                "  void create();\n",
                "  void validate();\n",
                "};\n",
            ),
        );
        write(
            "cpp/order.cpp",
            concat!(
                "#include \"order.hpp\"\n\n",
                "void OrderService::validate() {}\n",
                "void OrderService::create() {\n",
                "  this->validate();\n",
                "}\n",
            ),
        );
        write(
            "cpp/main.cpp",
            concat!(
                "#include <memory>\n",
                "#include \"order.hpp\"\n\n",
                "int main() {\n",
                "  std::unique_ptr<OrderService> svc = std::make_unique<OrderService>();\n",
                "  svc->create();\n",
                "  return 0;\n",
                "}\n",
            ),
        );

        // Transitive header include + namespaced class method & namespaced free function.
        write(
            "cpp/namespaced.hpp",
            concat!(
                "#pragma once\n",
                "namespace billing {\n",
                "class TaxEngine {\n",
                "public:\n",
                "  int calc();\n",
                "};\n",
                "void round_cents();\n",
                "}\n",
            ),
        );
        write(
            "cpp/facade.hpp",
            "#pragma once\n#include \"namespaced.hpp\"\n",
        );
        write(
            "cpp/namespaced.cpp",
            concat!(
                "#include \"facade.hpp\"\n\n",
                "int billing::TaxEngine::calc() {\n",
                "  billing::round_cents();\n",
                "  return 1;\n",
                "}\n",
                "void billing::round_cents() {}\n",
            ),
        );

        // Plain C `.h` prototype <-> `.c` definition + `static` internal helper safety.
        write(
            "c/api.h",
            concat!(
                "int compute_tax(int cents);\n",
                "int internal_helper(int x);\n",
            ),
        );
        write(
            "c/api.c",
            concat!(
                "#include \"api.h\"\n\n",
                "static int internal_helper(int x) { return x / 10; }\n",
                "int compute_tax(int cents) { return internal_helper(cents); }\n",
            ),
        );
        write(
            "c/main.c",
            concat!(
                "#include \"api.h\"\n",
                "int run_c_billing(int cents) { return compute_tax(cents); }\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let main_fn = index.select("cpp/main.cpp::main").unwrap();
            let create_decl = index.select("cpp/order.hpp::OrderService::create").unwrap();
            let create_impl = index.select("cpp/order.cpp::OrderService::create").unwrap();
            let validate_decl = index
                .select("cpp/order.hpp::OrderService::validate")
                .unwrap();
            let validate_impl = index
                .select("cpp/order.cpp::OrderService::validate")
                .unwrap();

            assert_eq!(
                index.c_cpp_impl_of(create_decl),
                Some(create_impl),
                "{label}: create decl -> impl bridge"
            );
            assert_eq!(
                index.c_cpp_decl_of(create_impl),
                Some(create_decl),
                "{label}: create impl <- decl bridge"
            );
            assert_eq!(
                index.c_cpp_impl_of(validate_decl),
                Some(validate_impl),
                "{label}: validate decl -> impl bridge"
            );
            // Unqualified `OrderService::create` disambiguates to the bridged implementation.
            assert_eq!(
                index.select("OrderService::create").unwrap(),
                create_impl,
                "{label}: OrderService::create selects bridged impl"
            );
            assert_eq!(
                index.select("OrderService::validate").unwrap(),
                validate_impl,
                "{label}: OrderService::validate selects bridged impl"
            );

            // End-to-end certain path: main -> order.hpp::create -> order.cpp::create -> order.hpp::validate -> order.cpp::validate
            let chain = index
                .path(main_fn, validate_impl)
                .unwrap_or_else(|| panic!("{label}: expected path from main to validate"));
            assert!(
                chain.iter().all(|(edge, rev)| !edge.inferred && !*rev),
                "{label}: path should use only forward certain edges: {chain:?}"
            );
            let nodes: Vec<&str> = chain
                .iter()
                .map(|(edge, _)| index.definitions[edge.to].qualified.as_str())
                .collect();
            assert_eq!(
                nodes,
                vec![
                    "cpp/order.hpp::OrderService::create",
                    "cpp/order.cpp::OrderService::create",
                    "cpp/order.hpp::OrderService::validate",
                    "cpp/order.cpp::OrderService::validate",
                ],
                "{label}: unexpected path hops"
            );

            // Transitive header include + namespaced method & free function.
            let calc_decl = index.select("cpp/namespaced.hpp::TaxEngine::calc").unwrap();
            let calc_impl = index
                .select("cpp/namespaced.cpp::billing::TaxEngine::calc")
                .unwrap();
            assert_eq!(
                index.c_cpp_impl_of(calc_decl),
                Some(calc_impl),
                "{label}: transitive namespaced method bridge"
            );
            let round_decl = index.select("cpp/namespaced.hpp::round_cents").unwrap();
            let round_impl = index
                .select("cpp/namespaced.cpp::billing::round_cents")
                .unwrap();
            assert_eq!(
                index.c_cpp_impl_of(round_decl),
                Some(round_impl),
                "{label}: transitive namespaced free-function bridge"
            );

            // C `.h` prototype <-> `.c` definition bridging + `static` internal linkage guard.
            let tax_decl = index.select("c/api.h::compute_tax").unwrap();
            let tax_impl = index.select("c/api.c::compute_tax").unwrap();
            let run_c = index.select("run_c_billing").unwrap();
            assert_eq!(
                index.c_cpp_impl_of(tax_decl),
                Some(tax_impl),
                "{label}: C compute_tax decl -> impl bridge"
            );
            assert_eq!(
                index.select("compute_tax").unwrap(),
                tax_impl,
                "{label}: unqualified compute_tax selects bridged impl"
            );
            let helper_decl = index.select("c/api.h::internal_helper").unwrap();
            let helper_impl = index.select("c/api.c::internal_helper").unwrap();
            assert_eq!(
                index.c_cpp_impl_of(helper_decl),
                None,
                "{label}: static internal_helper must never bridge to header decl"
            );
            let c_chain = index
                .path(run_c, helper_impl)
                .unwrap_or_else(|| panic!("{label}: expected C path run_c_billing -> helper"));
            let c_nodes: Vec<&str> = c_chain
                .iter()
                .map(|(edge, _)| index.definitions[edge.to].qualified.as_str())
                .collect();
            assert_eq!(
                c_nodes,
                vec![
                    "c/api.h::compute_tax",
                    "c/api.c::compute_tax",
                    "c/api.c::internal_helper",
                ],
                "{label}: unexpected C path hops"
            );
        }
    }

    #[test]
    fn cpp_header_impl_bridging_rejects_ambiguous_and_unrelated_namespaces() {
        if !Grammar::Cpp.is_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        // 1. Two unrelated namespaces `a::Foo::run` vs `b::Foo::run`:
        //    even when both headers are included together, `a` NEVER cross-links to `b`!
        write(
            "ns/a.hpp",
            "namespace a {\nclass Foo {\npublic:\n  void run();\n};\n}\n",
        );
        write(
            "ns/b.hpp",
            "namespace b {\nclass Foo {\npublic:\n  void run();\n};\n}\n",
        );
        write(
            "ns/a.cpp",
            "#include \"a.hpp\"\n#include \"b.hpp\"\nvoid a::Foo::run() {}\n",
        );
        write(
            "ns/b.cpp",
            "#include \"a.hpp\"\n#include \"b.hpp\"\nvoid b::Foo::run() {}\n",
        );
        // Mismatched namespace `c::Foo::run` including `a.hpp` only.
        write("ns/c.cpp", "#include \"a.hpp\"\nvoid c::Foo::run() {}\n");

        // 2. Anonymous namespace in `.cpp` must never bridge to header `anon_fn`.
        write("anon/free.hpp", "void anon_fn();\n");
        write(
            "anon/free.cpp",
            "#include \"free.hpp\"\nnamespace { void anon_fn() {} }\n",
        );

        // 3. Unincluded header must never bridge.
        write(
            "noinc/unincluded.hpp",
            "class Unincluded {\npublic:\n  void go();\n};\n",
        );
        write("noinc/unincluded.cpp", "void Unincluded::go() {}\n");

        // 4. Ambiguous dual headers declaring the same global class/method.
        write("dup/h1.hpp", "class Dup {\npublic:\n  void work();\n};\n");
        write("dup/h2.hpp", "class Dup {\npublic:\n  void work();\n};\n");
        write(
            "dup/dup.cpp",
            "#include \"h1.hpp\"\n#include \"h2.hpp\"\nvoid Dup::work() {}\n",
        );

        // 5. Ambiguous dual implementations of the same header declaration.
        write("multi/m.hpp", "void multi_fn();\n");
        write("multi/m1.cpp", "#include \"m.hpp\"\nvoid multi_fn() {}\n");
        write("multi/m2.cpp", "#include \"m.hpp\"\nvoid multi_fn() {}\n");

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let a_decl = index.select("ns/a.hpp::Foo::run").unwrap();
        let b_decl = index.select("ns/b.hpp::Foo::run").unwrap();
        let a_impl = index.select("ns/a.cpp::a::Foo::run").unwrap();
        let b_impl = index.select("ns/b.cpp::b::Foo::run").unwrap();
        let c_impl = index.select("ns/c.cpp::c::Foo::run").unwrap();

        assert_eq!(index.c_cpp_impl_of(a_decl), Some(a_impl));
        assert_eq!(index.c_cpp_impl_of(b_decl), Some(b_impl));
        assert_ne!(index.c_cpp_impl_of(a_decl), Some(b_impl));
        assert_ne!(index.c_cpp_impl_of(b_decl), Some(a_impl));
        assert_eq!(index.c_cpp_decl_of(c_impl), None);
        // Unqualified `Foo::run` stays ambiguous across unrelated namespaces.
        assert!(index.select("Foo::run").is_err());

        let anon_decl = index.select("anon/free.hpp::anon_fn").unwrap();
        assert_eq!(index.c_cpp_impl_of(anon_decl), None);

        let noinc_decl = index
            .select("noinc/unincluded.hpp::Unincluded::go")
            .unwrap();
        assert_eq!(index.c_cpp_impl_of(noinc_decl), None);

        let dup_impl = index.select("dup/dup.cpp::Dup::work").unwrap();
        assert_eq!(index.c_cpp_decl_of(dup_impl), None);

        let multi_decl = index.select("multi/m.hpp::multi_fn").unwrap();
        assert_eq!(index.c_cpp_impl_of(multi_decl), None);
    }

    #[test]
    fn nextjs_sveltekit_routes_openapi_concrete_urls_and_export_soundness() {
        if !Grammar::TypeScript.is_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
        write(
            "spec/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "paths:\n",
                "  /api/orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "    post:\n",
                "      operationId: updateOrder\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "  /api/items/{id}:\n",
                "    get:\n",
                "      operationId: getItem\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "    post:\n",
                "      operationId: updateItem\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        );
        // Next.js App Router with route group `(shop)`, HOF wrapper, and non-exported helper `DELETE`.
        write(
            "src/app/(shop)/api/orders/[id]/route.ts",
            concat!(
                "function DELETE() { return null; }\n",
                "export async function GET(req: Request) { return Response.json({}); }\n",
                "export const POST = withAuth(async (req: Request) => Response.json({}));\n",
            ),
        );
        // SvelteKit `+server.ts` with route group and non-exported helper `PATCH`.
        write(
            "src/routes/(shop)/api/items/[id]/+server.ts",
            concat!(
                "function PATCH() { return null; }\n",
                "export const GET = async () => Response.json({});\n",
                "export async function POST() { return Response.json({}); }\n",
            ),
        );
        // Frontend client using concrete URLs (`/api/orders/42`), template URLs, axios, ky, and negatives.
        write(
            "src/web/client.ts",
            concat!(
                "export async function loadRoutes(id: string, opts: any) {\n",
                "  await fetch('/api/orders/42');\n",
                "  await fetch(`/api/orders/${id}`, { method: 'POST' });\n",
                "  await axios.get('/api/items/99');\n",
                "  await ky.post('/api/items/99', { json: {} });\n",
                "  await fetch('/api/orders/42', { method: 'DELETE' });\n",
                "  await fetch('/api/items/99', { method: 'PATCH' });\n",
                "  await fetch('/api/orders/42', opts);\n",
                "}\n",
            ),
        );
        write(
            "tests/routes.test.ts",
            concat!(
                "it('fetches nextjs order', async () => {\n",
                "  await fetch('/api/orders/42');\n",
                "});\n",
                "it('posts sveltekit item', async () => {\n",
                "  await ky.post('/api/items/99', { json: {} });\n",
                "});\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            let next_get = index
                .select("src/app/(shop)/api/orders/[id]/route.ts::GET")
                .unwrap();
            let next_post = index
                .select("src/app/(shop)/api/orders/[id]/route.ts::POST")
                .unwrap();
            let next_priv_del = index
                .select("src/app/(shop)/api/orders/[id]/route.ts::DELETE")
                .unwrap();
            let sk_get = index
                .select("src/routes/(shop)/api/items/[id]/+server.ts::GET")
                .unwrap();
            let sk_post = index
                .select("src/routes/(shop)/api/items/[id]/+server.ts::POST")
                .unwrap();
            let sk_priv_patch = index
                .select("src/routes/(shop)/api/items/[id]/+server.ts::PATCH")
                .unwrap();
            let oa_get_order = index.select("spec/openapi.yaml::getOrder").unwrap();
            let oa_post_order = index.select("spec/openapi.yaml::updateOrder").unwrap();
            let oa_get_item = index.select("spec/openapi.yaml::getItem").unwrap();
            let oa_post_item = index.select("spec/openapi.yaml::updateItem").unwrap();
            let client = index.select("src/web/client.ts::loadRoutes").unwrap();

            // Handlers link cleanly to their OpenAPI endpoints.
            assert!(
                index
                    .outgoing(next_get)
                    .any(|e| e.to == oa_get_order && e.kind == Kind::Route),
                "{label}: Next.js GET -> OpenAPI getOrder"
            );
            assert!(
                index
                    .outgoing(next_post)
                    .any(|e| e.to == oa_post_order && e.kind == Kind::Route),
                "{label}: Next.js POST -> OpenAPI updateOrder"
            );
            assert!(
                index
                    .outgoing(sk_get)
                    .any(|e| e.to == oa_get_item && e.kind == Kind::Route),
                "{label}: SvelteKit GET -> OpenAPI getItem"
            );
            assert!(
                index
                    .outgoing(sk_post)
                    .any(|e| e.to == oa_post_item && e.kind == Kind::Route),
                "{label}: SvelteKit POST -> OpenAPI updateItem"
            );

            // Non-exported helpers are never registered as HTTP routes.
            let registered: HashSet<usize> = index.routes().map(|(_, id)| id).collect();
            assert!(!registered.contains(&next_priv_del), "{label}");
            assert!(!registered.contains(&sk_priv_patch), "{label}");

            // Concrete client URLs resolve cleanly to Next.js, SvelteKit, and OpenAPI!
            let edges: Vec<(usize, usize)> = index
                .outgoing(client)
                .filter(|e| e.kind == Kind::Route)
                .map(|e| (e.to, e.location.start))
                .collect();
            for expected in [
                (next_get, 2),
                (oa_get_order, 2),
                (next_post, 3),
                (oa_post_order, 3),
                (sk_get, 4),
                (oa_get_item, 4),
                (sk_post, 5),
                (oa_post_item, 5),
            ] {
                assert!(
                    edges.contains(&expected),
                    "{label}: missing route edge {expected:?} in {edges:?}"
                );
            }
            // Soundness: private DELETE/PATCH and ambiguous unknown-method `opts` must not link.
            assert!(
                !edges.iter().any(|&(_, line)| matches!(line, 6..=8)),
                "{label}: private or ambiguous HTTP call must not link: {edges:?}"
            );

            // `related_tests` traverses `Kind::Route` incoming edges on Next.js & SvelteKit handlers.
            let next_tests: Vec<&str> = index
                .related_tests(next_get, 10)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                next_tests
                    .iter()
                    .any(|t| t.contains("\"fetches nextjs order\"")),
                "{label}: Next.js GET missed direct fetch test: {next_tests:?}"
            );
            let sk_tests: Vec<&str> = index
                .related_tests(sk_post, 10)
                .into_iter()
                .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                .collect();
            assert!(
                sk_tests
                    .iter()
                    .any(|t| t.contains("\"posts sveltekit item\"")),
                "{label}: SvelteKit POST missed direct ky.post test: {sk_tests:?}"
            );
        }
    }

    #[test]
    fn orm_to_sql_prisma_and_rust_data_refs_resolve_cleanly() {
        if !Grammar::Sql.is_available() || !Grammar::TypeScript.is_available() {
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
            concat!(
                "CREATE TABLE purchase_orders (id INT PRIMARY KEY, total INT);\n",
                "CREATE TABLE app.order_items (id INT PRIMARY KEY, order_id INT REFERENCES purchase_orders(id));\n",
                "CREATE VIEW active_orders AS SELECT id FROM purchase_orders;\n",
            ),
        );
        write(
            "prisma/schema.prisma",
            concat!("model PurchaseOrder {\n", "  id Int @id\n", "}\n",),
        );
        write(
            "src/db/schema.ts",
            "export const purchaseOrders = pgTable(\"purchase_orders\", { id: serial(\"id\") });\n",
        );
        write(
            "src/repo/kysely.ts",
            concat!(
                "export function queryKysely(db: any) {\n",
                "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                "}\n",
                "export function queryKnex(knex: any) {\n",
                "  return knex(\"purchase_orders\").select();\n",
                "}\n",
                "@Entity(\"purchase_orders\")\n",
                "export class OrderEntity {\n",
                "  static recent() { return []; }\n",
                "}\n",
            ),
        );
        write(
            "tests/orm.test.ts",
            concat!(
                "import { OrderEntity } from '../src/repo/kysely';\n",
                "it('lists recent orders', () => {\n",
                "  OrderEntity.recent();\n",
                "});\n",
            ),
        );
        if Grammar::Python.is_available() {
            write(
                "py/models.py",
                concat!(
                    "class SaOrder(Base):\n",
                    "    __tablename__ = \"purchase_orders\"\n",
                    "    @classmethod\n",
                    "    def load_all(cls): return []\n",
                    "class DjangoOrder(models.Model):\n",
                    "    class Meta:\n",
                    "        db_table = \"purchase_orders\"\n",
                ),
            );
            write(
                "py/test_models.py",
                concat!(
                    "from py.models import SaOrder\n",
                    "def test_sa_load():\n",
                    "    SaOrder.load_all()\n",
                ),
            );
        }
        if Grammar::Java.is_available() {
            write(
                "java/OrderJpa.java",
                "@Table(name = \"purchase_orders\")\npublic class OrderJpa {}\n",
            );
        }
        if Grammar::Ruby.is_available() {
            write(
                "rb/order.rb",
                "class OrderRecord < ApplicationRecord\n  self.table_name = \"purchase_orders\"\nend\n",
            );
        }
        if Grammar::Php.is_available() {
            write(
                "php/Order.php",
                "<?php\nclass OrderModel extends Model {\n  protected $table = 'purchase_orders';\n}\n",
            );
        }

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let sql_orders = index.select("db/schema.sql::purchase_orders").unwrap();
        let prisma_order = index.select("prisma/schema.prisma::PurchaseOrder").unwrap();
        let has_data = |from_id: usize, to_id: usize| {
            index
                .outgoing(from_id)
                .any(|e| e.to == to_id && e.kind == Kind::Data && e.inferred)
        };

        // Prisma model bridges to SQL table.
        assert!(
            has_data(prisma_order, sql_orders),
            "Prisma PurchaseOrder must bridge to SQL purchase_orders"
        );
        // TS Drizzle (file-scope), Kysely, Knex, TypeORM all resolve to SQL purchase_orders.
        for sym in [
            "src/db/schema.ts",
            "src/repo/kysely.ts::queryKysely",
            "src/repo/kysely.ts::queryKnex",
            "src/repo/kysely.ts::OrderEntity",
        ] {
            let id = index.select(sym).unwrap();
            assert!(has_data(id, sql_orders), "{sym} -> SQL purchase_orders");
        }
        if Grammar::Python.is_available() {
            for sym in ["py/models.py::SaOrder", "py/models.py::DjangoOrder"] {
                let id = index.select(sym).unwrap();
                assert!(has_data(id, sql_orders), "{sym} -> SQL purchase_orders");
            }
        }
        if Grammar::Java.is_available() {
            let id = index.select("java/OrderJpa.java::OrderJpa").unwrap();
            assert!(has_data(id, sql_orders), "Java JPA -> SQL purchase_orders");
        }
        if Grammar::Ruby.is_available() {
            let id = index.select("rb/order.rb::OrderRecord").unwrap();
            assert!(
                has_data(id, sql_orders),
                "Ruby ActiveRecord -> SQL purchase_orders"
            );
        }
        if Grammar::Php.is_available() {
            let id = index.select("php/Order.php::OrderModel").unwrap();
            assert!(
                has_data(id, sql_orders),
                "PHP Eloquent -> SQL purchase_orders"
            );
        }

        // `related_tests` from SQL table walks through ORM model owned methods to TS & Python tests.
        let sql_tests: Vec<&str> = index
            .related_tests(sql_orders, 20)
            .into_iter()
            .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
            .collect();
        assert!(
            sql_tests
                .iter()
                .any(|t| t.contains("\"lists recent orders\"")),
            "SQL table missed TypeORM owned-method test: {sql_tests:?}"
        );
        if Grammar::Python.is_available() {
            assert!(
                sql_tests.iter().any(|t| t.ends_with("test_sa_load")),
                "SQL table missed SQLAlchemy owned-method test: {sql_tests:?}"
            );
        }

        // W32-5 Rust `Kind::Data` refs (`sqlx::query!`, `#[sea_orm]`, file-scope `diesel::table!`)
        // resolve cleanly to SQL tables and never falsely match same-named Rust symbols!
        let mut cache = Cache {
            version: VERSION,
            files: BTreeMap::new(),
            skipped_binaries: BTreeMap::new(),
        };
        let mut parsers = Parsers::default();
        let sql_facts = parsers
            .parse(
                Grammar::Sql,
                "CREATE TABLE purchase_orders (id INT);\nCREATE TABLE app.order_items (id INT);\n",
            )
            .unwrap();
        cache.files.insert(
            "db/schema.sql".into(),
            Parsed {
                digest: "sql".into(),
                syntax: Syntax::default(),
                error: None,
                foreign: Some(sql_facts),
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let rust_syntax = Syntax {
            symbols: vec![
                rust_syntax::Symbol {
                    bytes: 0..10,
                    name: "purchase_orders".into(),
                    path: vec!["purchase_orders".into()],
                    kind: "function".into(),
                    start: 1,
                    end: 1,
                    declaration: 1,
                    test: false,
                },
                rust_syntax::Symbol {
                    bytes: 11..30,
                    name: "load_orders".into(),
                    path: vec!["load_orders".into()],
                    kind: "function".into(),
                    start: 2,
                    end: 4,
                    declaration: 2,
                    test: false,
                },
            ],
            references: vec![
                Reference {
                    path: vec!["purchase_orders".into()],
                    module: Vec::new(),
                    from: Some(1),
                    kind: Kind::Data,
                    line: 3,
                    inferred_receiver: false,
                },
                Reference {
                    path: vec!["app".into(), "order_items".into()],
                    module: Vec::new(),
                    from: None,
                    kind: Kind::Data,
                    line: 6,
                    inferred_receiver: false,
                },
            ],
            ..Syntax::default()
        };
        cache.files.insert(
            "src/lib.rs".into(),
            Parsed {
                digest: "rs".into(),
                syntax: rust_syntax,
                error: None,
                foreign: None,
                helm: None,
                idl: None,
                cpp_namespaces: BTreeMap::new(),
                fingerprint: Fingerprint::default(),
                stamp: None,
            },
        );
        let mut manifests = BTreeMap::new();
        manifests.insert(
            "Cargo.toml".into(),
            "[package]\nname = \"rustsql\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                .parse()
                .unwrap(),
        );
        let (rust_idx, _) = Index::assemble(
            &cache,
            &manifests,
            &ProjectConfigs::default(),
            Refresh::default(),
            &Overlay::default(),
        );
        let rs_fn = rust_idx.select("rustsql::load_orders").unwrap();
        let rs_shadow = rust_idx.select("rustsql::purchase_orders").unwrap();
        let sql_po = rust_idx.select("db/schema.sql::purchase_orders").unwrap();
        let sql_items = rust_idx.select("db/schema.sql::app.order_items").unwrap();
        assert!(
            rust_idx
                .outgoing(rs_fn)
                .any(|e| e.to == sql_po && e.kind == Kind::Data && e.inferred),
            "Rust Kind::Data must link load_orders -> db/schema.sql::purchase_orders"
        );
        assert!(
            !rust_idx.outgoing(rs_fn).any(|e| e.to == rs_shadow),
            "Rust Kind::Data must never falsely resolve to same-named Rust fn purchase_orders"
        );
        assert!(
            rust_idx.incoming(sql_items).any(|e| e.from.is_none()
                && e.kind == Kind::Data
                && e.location.file == "src/lib.rs"
                && e.location.start == 6),
            "file-scope Rust Kind::Data (`diesel::table!`) must link to app.order_items"
        );

        // Prisma-only fallback (no `.sql` file): ORM `"app.purchase_orders"` resolves to `model PurchaseOrder`.
        let dir2 = TempDir::new().unwrap();
        fs::create_dir_all(dir2.path().join("prisma")).unwrap();
        fs::create_dir_all(dir2.path().join("src")).unwrap();
        fs::write(
            dir2.path().join("prisma/schema.prisma"),
            "model PurchaseOrder {\n  id Int @id\n}\n",
        )
        .unwrap();
        fs::write(
            dir2.path().join("src/repo.ts"),
            "export function findOrders(db: any) {\n  return db.selectFrom(\"app.purchase_orders\").selectAll();\n}\n",
        )
        .unwrap();
        let ws2 = Workspace::discover(Some(&dir2.path().canonicalize().unwrap())).unwrap();
        let idx2 = Index::open(&ws2).unwrap();
        let repo2 = idx2.select("src/repo.ts::findOrders").unwrap();
        let po2 = idx2.select("prisma/schema.prisma::PurchaseOrder").unwrap();
        assert!(
            idx2.outgoing(repo2)
                .any(|e| e.to == po2 && e.kind == Kind::Data && e.inferred),
            "ORM app.purchase_orders must fall back cleanly to Prisma model PurchaseOrder"
        );
    }

    #[test]
    fn go_generics_defer_python_async_fixture_and_cpp_template_nested_ns_index() {
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        // 1. Go generic receiver methods (`Repo[T]`), embedded generic struct (`OrderRepo`), `defer`/`go`.
        if Grammar::Go.is_available() {
            write("go.mod", "module example.com/demo\n\ngo 1.22\n");
            write(
                "app/repo.go",
                concat!(
                    "package app\n",
                    "type Order struct{}\n",
                    "func (o *Order) Total() int { return 1 }\n",
                    "type Repo[T any] struct { latest *T }\n",
                    "func NewRepo[T any]() *Repo[T] { return &Repo[T]{} }\n",
                    "func (r *Repo[T]) Save(v *T) { r.latest = v }\n",
                    "func (r *Repo[T]) Close() {}\n",
                    "func (r *Repo[T]) Flush() {}\n",
                    "func (r *Repo[T]) First() *T { return r.latest }\n",
                    "type OrderRepo struct { *Repo[Order] }\n",
                ),
            );
            write(
                "app/service.go",
                concat!(
                    "package app\n",
                    "func ProcessOrder(o *Order) int {\n",
                    "\trepo := &Repo[Order]{}\n",
                    "\tdefer repo.Close()\n",
                    "\tgo repo.Flush()\n",
                    "\trepo.Save(o)\n",
                    "\treturn repo.First().Total()\n",
                    "}\n",
                    "func UseEmbedded(o *Order) {\n",
                    "\tor := &OrderRepo{}\n",
                    "\tor.Save(o)\n",
                    "}\n",
                ),
            );
            write(
                "app/service_test.go",
                concat!(
                    "package app\n",
                    "import \"testing\"\n",
                    "func TestProcessOrder(t *testing.T) {\n",
                    "\tProcessOrder(&Order{})\n",
                    "}\n",
                    "func TestEmbeddedOrder(t *testing.T) {\n",
                    "\tUseEmbedded(&Order{})\n",
                    "}\n",
                ),
            );
            // Another package with its own `Save` method to prove same-package disambiguation.
            write(
                "billing/inv.go",
                "package billing\ntype Invoice struct{}\nfunc (i *Invoice) Save() {}\n",
            );
        }

        // 2. Python `@pytest.fixture` + `@pytest_asyncio.fixture`.
        if Grammar::Python.is_available() {
            write(
                "pyapp/service.py",
                concat!(
                    "class OrderService:\n",
                    "    def create(self): return 1\n",
                    "class ApiClient:\n",
                    "    async def fetch(self): return 2\n",
                ),
            );
            write(
                "pyapp/test_service.py",
                concat!(
                    "import pytest\n",
                    "from typing import AsyncIterator\n",
                    "from pyapp.service import OrderService, ApiClient\n",
                    "@pytest.fixture\n",
                    "def order_service() -> OrderService:\n",
                    "    return OrderService()\n",
                    "@pytest_asyncio.fixture\n",
                    "async def api_client() -> AsyncIterator[ApiClient]:\n",
                    "    yield ApiClient()\n",
                    "def test_fixture_create(order_service):\n",
                    "    assert order_service.create() == 1\n",
                    "async def test_async_fixture_fetch(api_client):\n",
                    "    assert await api_client.fetch() == 2\n",
                ),
            );
        }

        // 3. C++ templated member definitions + nested namespaces + inline namespace + overload/ambiguity guards.
        if Grammar::Cpp.is_available() {
            write(
                "cpp/orders_repo.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace a::b {\n",
                    "template <typename T>\n",
                    "class Repo {\n",
                    "public:\n",
                    "  void save(const T& item);\n",
                    "  void validate(const T& item);\n",
                    "  void overloaded(int x);\n",
                    "  void overloaded(double x);\n",
                    "};\n",
                    "void audit();\n",
                    "}\n",
                ),
            );
            write(
                "cpp/billing_repo.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace c::d {\n",
                    "template <typename T>\n",
                    "class Repo {\n",
                    "public:\n",
                    "  void save(const T& item);\n",
                    "  void validate(const T& item);\n",
                    "};\n",
                    "void audit();\n",
                    "}\n",
                ),
            );
            write(
                "cpp/orders_repo.cpp",
                concat!(
                    "#include \"orders_repo.hpp\"\n",
                    "#include \"billing_repo.hpp\"\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::validate(const T& item) {\n",
                    "  a::b::audit();\n",
                    "}\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::save(const T& item) {\n",
                    "  this->validate(item);\n",
                    "}\n",
                    "template <typename T>\n",
                    "void a::b::Repo<T>::overloaded(int x) {}\n",
                    "void a::b::audit() {}\n",
                ),
            );
            write(
                "cpp/inline_repo.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace core {\n",
                    "inline namespace v1 {\n",
                    "template <typename T>\n",
                    "class Store {\n",
                    "public:\n",
                    "  void put(const T& v);\n",
                    "};\n",
                    "}\n",
                    "}\n",
                ),
            );
            write(
                "cpp/inline_repo.cpp",
                concat!(
                    "#include \"inline_repo.hpp\"\n",
                    "template <typename T>\n",
                    "void core::Store<T>::put(const T& v) {}\n",
                ),
            );
            // Ambiguous dual inline namespaces must never merge.
            write(
                "cpp/ambig_inline.hpp",
                concat!(
                    "#pragma once\n",
                    "namespace ambig {\n",
                    "inline namespace v1 { void ping(); }\n",
                    "inline namespace v2 { void ping(); }\n",
                    "}\n",
                ),
            );
            write(
                "cpp/ambig_inline.cpp",
                "#include \"ambig_inline.hpp\"\nvoid ambig::ping() {}\n",
            );
        }

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let cold = Index::open(&ws).unwrap();
        let warm = Index::open(&ws).unwrap();
        assert_eq!(warm.refresh.parsed, 0);

        for (label, index) in [("cold", &cold), ("warm", &warm)] {
            if Grammar::Go.is_available() {
                for sym in [
                    "app/repo.go::Repo::Save",
                    "app/repo.go::Repo::Close",
                    "app/repo.go::Repo::Flush",
                    "app/repo.go::Order::Total",
                ] {
                    let id = index.select(sym).unwrap();
                    let tests: Vec<&str> = index
                        .related_tests(id, 10)
                        .into_iter()
                        .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                        .collect();
                    assert!(
                        tests.iter().any(|t| t.ends_with("TestProcessOrder")),
                        "{label}: Go {sym} missed TestProcessOrder in {tests:?}"
                    );
                }
                let save_id = index.select("app/repo.go::Repo::Save").unwrap();
                let save_tests: Vec<&str> = index
                    .related_tests(save_id, 10)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    save_tests.iter().any(|t| t.ends_with("TestEmbeddedOrder")),
                    "{label}: Go Repo::Save missed embedded OrderRepo TestEmbeddedOrder: {save_tests:?}"
                );
            }

            if Grammar::Python.is_available() {
                let create_id = index
                    .select("pyapp/service.py::OrderService::create")
                    .unwrap();
                let create_tests: Vec<&str> = index
                    .related_tests(create_id, 10)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    create_tests
                        .iter()
                        .any(|t| t.ends_with("test_fixture_create")),
                    "{label}: Python OrderService::create missed @pytest.fixture test: {create_tests:?}"
                );

                let fetch_id = index.select("pyapp/service.py::ApiClient::fetch").unwrap();
                let fetch_tests: Vec<&str> = index
                    .related_tests(fetch_id, 10)
                    .into_iter()
                    .map(|(tid, _, _)| index.definitions[tid].qualified.as_str())
                    .collect();
                assert!(
                    fetch_tests
                        .iter()
                        .any(|t| t.ends_with("test_async_fixture_fetch")),
                    "{label}: Python ApiClient::fetch missed @pytest_asyncio.fixture test: {fetch_tests:?}"
                );
            }

            if Grammar::Cpp.is_available() {
                let a_save_decl = index.select("cpp/orders_repo.hpp::Repo::save").unwrap();
                let a_save_impl = index
                    .select("cpp/orders_repo.cpp::a::b::Repo::save")
                    .unwrap();
                let a_val_decl = index.select("cpp/orders_repo.hpp::Repo::validate").unwrap();
                let a_val_impl = index
                    .select("cpp/orders_repo.cpp::a::b::Repo::validate")
                    .unwrap();
                let a_audit_decl = index.select("cpp/orders_repo.hpp::audit").unwrap();
                let a_audit_impl = index.select("cpp/orders_repo.cpp::a::b::audit").unwrap();
                let c_save_decl = index.select("cpp/billing_repo.hpp::Repo::save").unwrap();

                // Templated nested-namespace `.hpp` <-> `.cpp` bridging.
                assert_eq!(
                    index.c_cpp_impl_of(a_save_decl),
                    Some(a_save_impl),
                    "{label}"
                );
                assert_eq!(index.c_cpp_impl_of(a_val_decl), Some(a_val_impl), "{label}");
                assert_eq!(
                    index.c_cpp_impl_of(a_audit_decl),
                    Some(a_audit_impl),
                    "{label}"
                );
                // Distinct namespace `c::d::Repo::save` must never cross-link!
                assert_eq!(index.c_cpp_impl_of(c_save_decl), None, "{label}");

                // Namespace-aware `this->validate(item)` and `a::b::audit()` resolve cleanly
                // even when BOTH `orders_repo.hpp` (`a::b`) and `billing_repo.hpp` (`c::d`) are included!
                assert!(
                    index
                        .outgoing(a_save_impl)
                        .any(|e| e.to == a_val_decl && !e.inferred),
                    "{label}: a::b::Repo<T>::save -> this->validate() must disambiguate to a::b"
                );
                assert!(
                    index
                        .outgoing(a_val_impl)
                        .any(|e| e.to == a_audit_decl && !e.inferred),
                    "{label}: a::b::Repo<T>::validate -> a::b::audit() must disambiguate to a::b"
                );

                // Distinct overloads `overloaded(int)` / `overloaded(double)` must NEVER falsely merge!
                let overload_impl = index
                    .select("cpp/orders_repo.cpp::a::b::Repo::overloaded")
                    .unwrap();
                assert_eq!(
                    index.c_cpp_decl_of(overload_impl),
                    None,
                    "{label}: overloaded C++ methods must never falsely bridge"
                );

                // Inline namespace elision `core::inline v1::Store<T>::put` <-> `core::Store<T>::put`.
                let put_decl = index.select("cpp/inline_repo.hpp::Store::put").unwrap();
                let put_impl = index
                    .select("cpp/inline_repo.cpp::core::Store::put")
                    .unwrap();
                assert_eq!(
                    index.c_cpp_impl_of(put_decl),
                    Some(put_impl),
                    "{label}: inline namespace templated member bridge"
                );

                // Ambiguous dual inline namespaces (`v1` + `v2`) must NOT merge.
                let ambig_impl = index.select("cpp/ambig_inline.cpp::ambig::ping").unwrap();
                assert_eq!(
                    index.c_cpp_decl_of(ambig_impl),
                    None,
                    "{label}: ambiguous inline namespaces must not bridge"
                );
            }
        }
    }

    #[test]
    fn p0g_wires_asyncapi_topics_prisma_map_proto_http_graphql_and_grpc_clients() {
        assert_eq!(FACTS_VERSION, 37);

        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };

        // 1. AsyncAPI 3.x channel with address `orders.created` + AsyncAPI 2.x `orders/shipped`.
        write(
            "spec/asyncapi.yaml",
            concat!(
                "asyncapi: 3.0.0\n",
                "info:\n",
                "  title: Orders Events\n",
                "  version: 1.0.0\n",
                "channels:\n",
                "  ordersCreated:\n",
                "    address: orders.created\n",
                "  ordersShipped:\n",
                "    address: orders/shipped\n",
                "operations:\n",
                "  publishOrderCreated:\n",
                "    action: send\n",
                "    channel:\n",
                "      $ref: '#/channels/ordersCreated'\n",
            ),
        );

        // 2. Prisma `@@map("purchase_orders")` and `@@schema("billing") + @@map("customer_invoices")` <-> SQL.
        write(
            "prisma/schema.prisma",
            concat!(
                "model Order {\n",
                "  id Int @id\n",
                "  @@map(\"purchase_orders\")\n",
                "}\n",
                "model Invoice {\n",
                "  id Int @id\n",
                "  @@schema(\"billing\")\n",
                "  @@map(\"customer_invoices\")\n",
                "}\n",
                "model AuditLog {\n",
                "  id Int @id\n",
                "  @@map(\"audit_entries\")\n",
                "}\n",
            ),
        );
        write(
            "db/schema.sql",
            concat!(
                "CREATE TABLE purchase_orders (id INT PRIMARY KEY);\n",
                "CREATE TABLE billing.customer_invoices (id INT PRIMARY KEY);\n",
            ),
        );

        // 3. Protobuf with `option (google.api.http)` AND OpenAPI sharing `POST /v1/orders`.
        write(
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "package acme.v1;\n",
                "message CreateOrderRequest { string sku = 1; }\n",
                "message OrderReply { string id = 1; }\n",
                "service OrderService {\n",
                "  rpc CreateOrder(CreateOrderRequest) returns (OrderReply) {\n",
                "    option (google.api.http) = {\n",
                "      post: \"/v1/orders\"\n",
                "      body: \"*\"\n",
                "    };\n",
                "  }\n",
                "}\n",
            ),
        );
        write(
            "spec/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "info:\n",
                "  title: Orders API\n",
                "  version: 1.0.0\n",
                "paths:\n",
                "  /v1/orders:\n",
                "    post:\n",
                "      operationId: createOrderHttp\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        );

        // 4. GraphQL schema + competing unrelated TS `OrderRepo::getOrder` / `OrderRepo::cancelOrder`.
        write(
            "schema/orders.graphql",
            concat!(
                "type OrderView { id: ID! }\n",
                "type Query { getOrder(id: ID!): OrderView }\n",
                "type Mutation { cancelOrder(id: ID!): OrderView }\n",
            ),
        );
        write(
            "web/repo.ts",
            concat!(
                "export class OrderRepo {\n",
                "  getOrder(id: string) { return id; }\n",
                "  cancelOrder(id: string) { return id; }\n",
                "}\n",
            ),
        );
        write(
            "web/client.ts",
            concat!(
                "import { gql } from '@apollo/client';\n",
                "import { OrderServicePromiseClient, OrderServiceGrpcClient } from './orders_grpc_web_pb';\n",
                "export async function emitOrderCreated(producer: any) {\n",
                "  return producer.send({ topic: 'orders.created', messages: [] });\n",
                "}\n",
                "export async function emitOrderShipped(producer: any) {\n",
                "  return producer.send({ topic: 'orders.shipped', messages: [] });\n",
                "}\n",
                "export async function postOrderRest() {\n",
                "  return fetch('/v1/orders', { method: 'POST' });\n",
                "}\n",
                "export function fetchOrderGql() {\n",
                "  return gql`query { getOrder(id: \"1\") { id } }`;\n",
                "}\n",
                "export function cancelOrderGql() {\n",
                "  return gql`mutation { cancelOrder(id: \"1\") { id } }`;\n",
                "}\n",
                "export function callPromiseClient(client: OrderServicePromiseClient, req: CreateOrderRequest) {\n",
                "  return client.createOrder(req);\n",
                "}\n",
                "export function callGrpcClient(client: OrderServiceGrpcClient, req: CreateOrderRequest) {\n",
                "  return client.createOrder(req);\n",
                "}\n",
                "export function loadAuditEntries(db: any) {\n",
                "  return db.selectFrom('audit_entries').selectAll();\n",
                "}\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let ch_created = index.select("spec/asyncapi.yaml::ordersCreated").unwrap();
        let ch_shipped = index.select("spec/asyncapi.yaml::ordersShipped").unwrap();
        let prisma_order = index.select("prisma/schema.prisma::Order").unwrap();
        let prisma_invoice = index.select("prisma/schema.prisma::Invoice").unwrap();
        let prisma_audit = index.select("prisma/schema.prisma::AuditLog").unwrap();
        let proto_rpc = index.select("OrderService::CreateOrder").unwrap();
        let oa_post = index.select("createOrderHttp").unwrap();
        let gql_query = index.select("Query::getOrder").unwrap();
        let gql_mut = index.select("Mutation::cancelOrder").unwrap();

        // Protobuf `option (google.api.http)` links directly to OpenAPI route too!
        assert!(
            index
                .outgoing(proto_rpc)
                .any(|e| e.to == oa_post && e.kind == Kind::Route),
            "Protobuf google.api.http rpc should link to OpenAPI endpoint"
        );

        if Grammar::Sql.is_available() {
            let sql_po = index.select("db/schema.sql::purchase_orders").unwrap();
            let sql_inv = index
                .select("db/schema.sql::billing.customer_invoices")
                .unwrap();
            assert!(
                index
                    .outgoing(prisma_order)
                    .any(|e| e.to == sql_po && e.kind == Kind::Data),
                "Prisma @@map(\"purchase_orders\") must emit Kind::Data edge to SQL table"
            );
            assert!(
                index
                    .outgoing(prisma_invoice)
                    .any(|e| e.to == sql_inv && e.kind == Kind::Data),
                "Prisma @@schema(\"billing\") + @@map(\"customer_invoices\") must emit Kind::Data edge to SQL table"
            );
        }

        if Grammar::TypeScript.is_available() {
            let emit_created = index.select("emitOrderCreated").unwrap();
            let emit_shipped = index.select("emitOrderShipped").unwrap();
            assert!(
                index
                    .outgoing(emit_created)
                    .any(|e| e.to == ch_created && e.kind == Kind::Reference),
                "producer.send({{ topic: 'orders.created' }}) must link to AsyncAPI channel"
            );
            assert!(
                index
                    .outgoing(emit_shipped)
                    .any(|e| e.to == ch_shipped && e.kind == Kind::Reference),
                "producer.send({{ topic: 'orders.shipped' }}) must link via compact topic to orders/shipped"
            );

            let post_rest = index.select("postOrderRest").unwrap();
            assert!(
                index
                    .outgoing(post_rest)
                    .any(|e| e.to == proto_rpc && e.kind == Kind::Route),
                "fetch('/v1/orders', POST) must link to Protobuf google.api.http rpc even alongside OpenAPI"
            );
            assert!(
                index
                    .outgoing(post_rest)
                    .any(|e| e.to == oa_post && e.kind == Kind::Route),
                "fetch('/v1/orders', POST) must still link to OpenAPI endpoint too"
            );

            let repo_get = index.select("OrderRepo::getOrder").unwrap();
            let repo_cancel = index.select("OrderRepo::cancelOrder").unwrap();
            let gql_q_fn = index.select("fetchOrderGql").unwrap();
            let gql_m_fn = index.select("cancelOrderGql").unwrap();
            assert!(
                index.outgoing(gql_q_fn).any(|e| e.to == gql_query),
                "TS gql`query {{ getOrder }}` must resolve to GraphQL Query::getOrder"
            );
            assert!(
                !index.outgoing(gql_q_fn).any(|e| e.to == repo_get),
                "TS OrderRepo::getOrder must NOT hijack gql`query {{ getOrder }}`"
            );
            assert!(
                index.outgoing(gql_m_fn).any(|e| e.to == gql_mut),
                "TS gql`mutation {{ cancelOrder }}` must resolve to GraphQL Mutation::cancelOrder"
            );
            assert!(
                !index.outgoing(gql_m_fn).any(|e| e.to == repo_cancel),
                "TS OrderRepo::cancelOrder must NOT hijack gql`mutation {{ cancelOrder }}`"
            );

            let promise_fn = index.select("callPromiseClient").unwrap();
            let grpc_fn = index.select("callGrpcClient").unwrap();
            assert!(
                index.outgoing(promise_fn).any(|e| e.to == proto_rpc),
                "OrderServicePromiseClient.createOrder must link to OrderService::CreateOrder"
            );
            assert!(
                index.outgoing(grpc_fn).any(|e| e.to == proto_rpc),
                "OrderServiceGrpcClient.createOrder must link to OrderService::CreateOrder"
            );

            // ORM query for Prisma @@map("audit_entries") resolves to Prisma AuditLog even without SQL table!
            let audit_fn = index.select("loadAuditEntries").unwrap();
            assert!(
                index
                    .outgoing(audit_fn)
                    .any(|e| e.to == prisma_audit && e.kind == Kind::Data),
                "ORM query for 'audit_entries' must resolve to Prisma @@map model AuditLog"
            );
        }
    }
}
