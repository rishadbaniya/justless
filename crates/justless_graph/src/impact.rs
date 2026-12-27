//! `justless affected`: a reverse walk from a symbol, a file or the current Git
//! changes to the code that depends on it, followed by the tests that reach it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::Path;

use anyhow::{Result, bail, ensure};
use clap::{Arg, ArgGroup, ArgMatches, Command};
use serde_json::{Map, json};

use crate::cargo_cmd::{CargoWorkspaceInfo, cargo_test_cmd, clip_name, format_cargo_command};
use crate::context::{
    Change, Deletion, Since, changes, edge_relationship, is_trait_dispatch_edge, parent_rust_trait,
    rust_trait_methods,
};
use crate::index::{Definition, Edge, Index};
use crate::map::{Fill, Section, emit_measured, is_test_file, label, name, node, plural};
use justless_core::workspace::{Location, Workspace};
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::Kind;

/// New dependents followed from any one symbol. Certain links sort first.
const FAN_OUT: usize = 256;
/// Maximum symbol name bytes in compact display lines (matches `map`/`review`).
const NAME_BYTES: usize = 80;

/// Whether `file` is `directory` or lies below it. The empty directory holds everything.
pub fn under(file: &str, directory: &str) -> bool {
    directory.is_empty()
        || file == directory
        || file
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn js_test_stem(file: &str) -> Option<&str> {
    const EXTS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs"];
    let name = file.rsplit('/').next().unwrap_or(file);
    EXTS.iter().find_map(|ext| name.strip_suffix(ext))
}

/// Whether `file` matches Deno's default `deno test` discovery conventions
/// (`*_test.<ext>`, `*.test.<ext>`, or `test.<ext>`).
pub fn is_deno_test_file(file: &str) -> bool {
    js_test_stem(file)
        .is_some_and(|stem| stem == "test" || stem.ends_with("_test") || stem.ends_with(".test"))
}

/// Whether `file` looks like a Dart/Flutter test file (`test/.../*_test.dart`).
pub fn is_dart_test_path(file: &str) -> bool {
    file.ends_with("_test.dart") && (file.starts_with("test/") || file.contains("/test/"))
}

/// Whether a `pubspec.yaml` declares a Flutter SDK dependency (`sdk: flutter`).
pub fn is_flutter_pubspec(workspace: &Workspace, pubspec: &str) -> bool {
    let Ok(text) = justless_core::text::read_regular_to_string(&workspace.root.join(pubspec))
    else {
        return false;
    };
    text.lines().any(|raw| {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        line.strip_prefix("sdk:")
            .is_some_and(|rest| rest.trim().trim_matches(['"', '\'']) == "flutter")
    })
}
/// Dependents gathered across the whole walk.
const MAX_REACHED: usize = 5000;
/// Tests named in one suggested command.
const FILTERS: usize = 8;

pub fn command() -> Command<'static> {
    Command::new("affected")
        .about("Show what depends on a symbol, file or the current Git changes, and the tests that reach it")
        .arg(
            Arg::new("target")
                .value_name("TARGET")
                .help("Symbol name or workspace-relative file"),
        )
        .arg(
            Arg::new("changes")
                .long("changes")
                .help("Start from the symbols in current Git changes"),
        )
        .arg(
            Arg::new("staged")
                .long("staged")
                .requires("changes")
                .help("Use staged changes"),
        )
        .arg(
            justless_core::cli_args::base_arg()
                .requires("changes")
                .conflicts_with("staged"),
        )
        .group(
            ArgGroup::new("input")
                .required(true)
                .args(&["target", "changes"]),
        )
        .arg(justless_core::cli_args::number("depth", "3", "Dependency hops to follow"))
        .arg(justless_core::cli_args::budget())
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print the selected items as JSON"),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let budget = justless_core::cli_args::context_budget(workspace, matches)?;
    let depth = justless_core::cli_args::read_num(matches, "depth", 1)?;
    let index = Index::open(workspace)?;
    let definitions = &index.definitions;
    let mut summary = Map::new();
    for key in ["dependents", "tests", "commands"] {
        summary.insert(key.into(), json!([]));
    }
    let mut sections = Vec::new();
    let (subject, seeds, possible, ignored_scopes, extra_referenced) =
        match matches.value_of("target") {
            Some(target) => match resolve(&index, target)? {
                ResolvedTarget::File { file, seeds } => {
                    let subject = format!("{file} ({})", plural(seeds.len(), "symbol"));
                    summary.insert("target".into(), json!({"file": file}));
                    (subject, seeds, BTreeSet::new(), BTreeSet::new(), Vec::new())
                }
                ResolvedTarget::Symbol { id } => {
                    summary.insert("target".into(), node(&definitions[id]));
                    (
                        label(&definitions[id]),
                        vec![id],
                        BTreeSet::new(),
                        BTreeSet::new(),
                        Vec::new(),
                    )
                }
                ResolvedTarget::RustModule {
                    id,
                    root_file,
                    files: module_files,
                    seeds,
                    member_count,
                } => {
                    let extra_files = module_files.len().saturating_sub(1);
                    let scope_note = if extra_files == 0 {
                        format!("{root_file}, {}", plural(member_count, "symbol"))
                    } else {
                        format!(
                            "{root_file} +{}, {}",
                            plural(extra_files, "file"),
                            plural(member_count, "symbol")
                        )
                    };
                    let subject = format!("{} ({scope_note})", label(&definitions[id]));
                    let mut target_json = node(&definitions[id]);
                    target_json["module_file"] = json!(root_file);
                    target_json["module_symbols"] = json!(member_count);
                    summary.insert("target".into(), target_json);
                    let extra_ref: Vec<String> = module_files.iter().cloned().collect();
                    (subject, seeds, BTreeSet::new(), module_files, extra_ref)
                }
            },
            None => {
                let since = Since::resolve(
                    workspace,
                    matches.is_present("staged"),
                    matches.value_of("base"),
                )?;
                let (seeds, section) = changed(workspace, &index, &since)?;
                let Seeds {
                    all: seeds,
                    possible,
                } = seeds;
                let seeds: Vec<usize> = seeds.into_iter().collect();
                if section.lines.is_empty() {
                    let out = if matches.is_present("json") {
                        summary.insert("changed".into(), json!([]));
                        summary.insert("reached".into(), json!(0));
                        serde_json::to_string(&summary)?
                    } else {
                        since.nothing_changed(workspace)
                    } + "\n";
                    std::io::stdout().lock().write_all(out.as_bytes())?;
                    justless_state::history::record_graph_files(
                        workspace,
                        "affected",
                        out.len() as u64,
                        std::iter::empty(),
                    );
                    return Ok(());
                }
                sections.push(section);
                (
                    format!("changes ({})", plural(seeds.len(), "changed symbol")),
                    seeds,
                    possible,
                    BTreeSet::new(),
                    Vec::new(),
                )
            }
        };

    let walk = walk_from_excluding(&index, &seeds, &possible, &ignored_scopes, depth, true);
    let reached: usize = walk.levels.iter().map(Vec::len).sum();
    let header = vec![format!(
        "Affected by {subject} · {} within {}",
        plural(reached, "dependent"),
        plural(depth, "hop")
    )];
    let first_distance = sections.len();
    let single_seed = (seeds.len() == 1).then(|| seeds[0]);
    sections.extend(distance_sections(&index, &walk, single_seed));
    let (tests, files, extra_notes) = tests(workspace, &index, &seeds, &possible, &walk);
    let tests_at = sections.len();
    sections.push(test_section(&index, &tests, &files));
    sections.extend(command_section(workspace, &index, &tests, &files));
    let mut footer = notes(&index, &walk, depth);
    footer.extend(extra_notes);

    // Commands and tests are the payoff, so they claim space first. Nearer
    // dependents come next, and the list of changed symbols fills last.
    let mut order: Vec<usize> = (tests_at..sections.len()).rev().collect();
    order.extend(first_distance..tests_at);
    order.extend(0..first_distance);
    summary.insert("depth".into(), json!(depth));
    summary.insert("reached".into(), json!(reached));
    summary.insert("beyond_depth".into(), json!(walk.beyond));
    summary.insert("notes".into(), json!(footer));
    summary.insert("capped".into(), json!(walk.full || !walk.fanned.is_empty()));
    let (shown_bytes, _) = emit_measured(
        &header,
        &sections,
        &footer,
        &order,
        Fill::InOrder,
        budget,
        matches.is_present("json").then_some(summary),
    )?;
    // The files of the target or changes, of every dependent reached and of the
    // tests found, whether or not the budget left room to list them.
    let mut referenced: BTreeSet<&str> = seeds
        .iter()
        .map(|&id| definitions[id].location.file.as_str())
        .collect();
    referenced.extend(extra_referenced.iter().map(String::as_str));
    referenced.extend(
        walk.levels
            .iter()
            .flatten()
            .map(|reach| match reach.dependent {
                Dependent::Symbol(id) => definitions[id].location.file.as_str(),
                Dependent::Scope(file) => file,
            }),
    );
    referenced.extend(
        tests
            .iter()
            .map(|&(id, ..)| definitions[id].location.file.as_str()),
    );
    referenced.extend(files.keys().map(String::as_str));
    justless_state::history::record_graph_files(workspace, "affected", shown_bytes, referenced);
    Ok(())
}

fn distance_sections(index: &Index, walk: &Walk, single_seed: Option<usize>) -> Vec<Section> {
    let definitions = &index.definitions;
    let mut sections = Vec::new();
    for (offset, level) in walk.levels.iter().enumerate() {
        let distance = offset + 1;
        let mut section = Section::new(
            "dependents",
            format!("Distance {distance} · {}", level.len()),
            4,
        );
        for reach in level {
            let (who, dependent) = match reach.dependent {
                Dependent::Symbol(id) => (label(&definitions[id]), node(&definitions[id])),
                Dependent::Scope(file) => (
                    "file scope".to_owned(),
                    json!({"kind": "file scope", "file": file, "start": reach.edge.location.start, "end": reach.edge.location.end}),
                ),
            };
            let via = name(&definitions[reach.via]);
            let rel = edge_relationship(index, reach.edge);
            section.push(
                format!(
                    "  {who} · {}{} at {}{}",
                    if reach.possible { "possible " } else { "" },
                    rel,
                    reach.edge.location,
                    if distance > 1 || single_seed != Some(reach.via) {
                        format!(" → {}", clip_name(via, NAME_BYTES))
                    } else {
                        String::new()
                    }
                ),
                json!({
                    "distance": distance,
                    "dependent": dependent,
                    "relationship": rel,
                    "at": reach.edge.location.to_string(),
                    "possible": reach.possible,
                    "via": via,
                }),
            );
        }
        sections.push(section);
    }
    sections
}

fn test_section(index: &Index, tests: &[(usize, usize, bool)], files: &TestFiles) -> Section {
    let definitions = &index.definitions;
    let mut section = Section::new("tests", format!("Tests · {}", tests.len() + files.len()), 6);
    let possible = |possible: bool| if possible { "possible · " } else { "" };
    for &(id, hops, inferred) in tests {
        let mut value = node(&definitions[id]);
        value["hops"] = json!(hops);
        value["possible"] = json!(inferred);
        section.push(
            format!(
                "  {} · {}{}",
                label(&definitions[id]),
                possible(inferred),
                distance(hops)
            ),
            value,
        );
    }
    for (file, info) in files {
        let note = info
            .note
            .as_deref()
            .map(|why| format!(" ({why})"))
            .unwrap_or_default();
        let mut value = json!({
            "file": file,
            "kind": "test file",
            "at": info.at.to_string(),
            "hops": info.hops,
            "possible": info.possible,
        });
        if let Some(why) = &info.note {
            value["note"] = json!(why);
        }
        section.push(
            format!(
                "  {file} · test file at {}{note} · {}{}",
                info.at,
                possible(info.possible),
                distance(info.hops)
            ),
            value,
        );
    }
    if section.lines.is_empty() {
        section.title = format!(
            "Tests · none reach the target through indexed links. Search with {} find.",
            index.justless
        );
    }
    section
}

fn command_section(
    workspace: &Workspace,
    index: &Index,
    tests: &[(usize, usize, bool)],
    files: &TestFiles,
) -> Option<Section> {
    let (commands, left) = commands(workspace, index, tests, files);
    if commands.is_empty() {
        return None;
    }
    let title = if left > 0 {
        format!("Run · first {FILTERS} tests per command, {left} more not included")
    } else {
        "Run".into()
    };
    let mut section = Section::new("commands", title, usize::MAX);
    for command in commands {
        section.push(format!("  {command}"), json!(command));
    }
    Some(section)
}

/// Says where the walk stopped short of every dependent.
fn notes(index: &Index, walk: &Walk, depth: usize) -> Vec<String> {
    let mut notes = Vec::new();
    if walk.beyond > 0 {
        notes.push(format!(
            "Depth limit: {} past {}. Raise --depth to follow them.",
            plural(walk.beyond, "more dependent"),
            plural(depth, "hop")
        ));
    }
    for &(id, dependents) in walk.fanned.iter().take(2) {
        notes.push(format!(
            "Fan-out cap: followed {FAN_OUT} of {dependents} dependents of {}.",
            label(&index.definitions[id])
        ));
    }
    if walk.fanned.len() > 2 {
        notes.push(format!(
            "Fan-out cap also applied to {} more.",
            plural(walk.fanned.len() - 2, "symbol")
        ));
    }
    if walk.full {
        notes.push(format!("Walk cap: stopped after {MAX_REACHED} dependents."));
    }
    notes
}

fn distance(hops: usize) -> String {
    if hops == 0 {
        "target itself".into()
    } else {
        plural(hops, "hop")
    }
}

enum ResolvedTarget {
    File {
        file: String,
        seeds: Vec<usize>,
    },
    Symbol {
        id: usize,
    },
    RustModule {
        id: usize,
        root_file: String,
        files: BTreeSet<String>,
        seeds: Vec<usize>,
        member_count: usize,
    },
}

#[cfg(test)]
impl ResolvedTarget {
    fn into_seeds(self) -> Vec<usize> {
        match self {
            Self::File { seeds, .. } | Self::RustModule { seeds, .. } => seeds,
            Self::Symbol { id } => vec![id],
        }
    }
}

/// A file path selects every symbol in the file. A file-backed Rust `mod foo;`
/// declaration expands to the module declaration plus its backing definitions.
/// Otherwise the target names one symbol.
fn resolve(index: &Index, target: &str) -> Result<ResolvedTarget> {
    let file = target.trim_start_matches("./");
    if index.files.contains_key(file) {
        let mut seeds = index.at(&Location {
            file: file.to_owned(),
            start: 1,
            end: usize::MAX,
        });
        ensure!(
            !seeds.is_empty(),
            "{file} has no indexed symbols. Use {} find for its text.",
            index.justless
        );
        seeds.sort_by_key(|&id| (&index.definitions[id].location, id));
        return Ok(ResolvedTarget::File {
            file: file.to_owned(),
            seeds,
        });
    }
    match index.select(target) {
        Ok(id) => {
            if let Some(module_info) = index.rust_module_info(id, |_| true) {
                let mut members = module_info.members;
                members.sort_by_key(|&mid| (&index.definitions[mid].location, mid));
                members.dedup();
                let member_count = members.len();
                let mut seeds = Vec::with_capacity(member_count + 1);
                seeds.push(id);
                for mid in members {
                    if mid != id {
                        seeds.push(mid);
                    }
                }
                return Ok(ResolvedTarget::RustModule {
                    id,
                    root_file: module_info.root_file,
                    files: module_info.files,
                    seeds,
                    member_count,
                });
            }
            Ok(ResolvedTarget::Symbol { id })
        }
        Err(error) if target.contains('/') && error.to_string().starts_with("symbol not found") => {
            bail!("{target} is not an indexed file or symbol")
        }
        Err(error) => Err(error),
    }
}

/// Symbols the walk starts from, and those among them only possibly affected.
#[derive(Default)]
struct Seeds {
    all: BTreeSet<usize>,
    possible: BTreeSet<usize>,
}

impl Seeds {
    /// Adds a seed. Says whether that is worth a line: a new seed, or a certain
    /// reason for one that was only possible.
    fn add(&mut self, id: usize, possible: bool) -> bool {
        if self.all.insert(id) {
            if possible {
                self.possible.insert(id);
            }
            true
        } else {
            !possible && self.possible.remove(&id)
        }
    }
}

/// What the symbols removed by a set of changes are followed with.
struct Removals {
    /// The index rebuilt with every removed definition restored, and the ids
    /// each took there, in the order the deletions list them.
    rebuilt: Option<(Index, Vec<Vec<usize>>)>,
    /// The remaining mentions of each removed name.
    searches: BTreeMap<String, Mentions>,
}

/// The name code uses for a symbol listed as `Type::name` or `name`.
fn short_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// Searches for each removed name, then restores every removed definition at
/// once in a rebuilt index, so the references that remain resolve as if each
/// still existed. The Rust files that name one are parsed again with their
/// macro bodies there, so a call such as `ensure!(check(x))` resolves too.
fn removals(workspace: &Workspace, index: &Index, changes: &[(String, Change)]) -> Removals {
    let mut removed = Vec::new();
    let mut searches = BTreeMap::new();
    for (file, change) in changes {
        let Change::Deleted(deletions) = change else {
            continue;
        };
        for deletion in deletions {
            removed.extend(
                deletion
                    .removed
                    .iter()
                    .map(|(_, definition)| (file.as_str(), definition)),
            );
            for (name, kind) in &deletion.symbols {
                let short = short_name(name);
                if kind != "import" && !searches.contains_key(short) {
                    searches.insert(short.to_owned(), mentions(workspace, index, short));
                }
            }
        }
    }
    let rust: BTreeSet<&String> = searches
        .values()
        .flat_map(|search: &Mentions| &search.lines)
        .map(|mention| &mention.file)
        .filter(|file| file.ends_with(".rs"))
        .collect();
    let texts: Vec<(&str, String)> = rust
        .into_iter()
        .filter_map(|file| {
            let text =
                justless_core::text::read_regular_to_string(&workspace.source_path(file).ok()?)
                    .ok()?;
            Some((file.as_str(), text))
        })
        .collect();
    let wider: Vec<(&str, &str)> = texts
        .iter()
        .map(|(file, text)| (*file, text.as_str()))
        .collect();
    let rebuilt = if removed.is_empty() && wider.is_empty() {
        None
    } else {
        index.with_removed(&removed, &wider)
    };
    Removals { rebuilt, searches }
}

/// Seed the walk for lines removed without a replacement. A removed symbol no
/// longer exists, so its impact starts at the code that still references it.
/// Lines removed inside a surviving symbol change that symbol. Anything else,
/// such as an import, is reported as unknown rather than pinned on a neighbor.
fn deleted(
    index: &Index,
    removals: &Removals,
    restored: &[Vec<usize>],
    file: &str,
    deletion: &Deletion,
    seeds: &mut Seeds,
    section: &mut Section,
) {
    let definitions = &index.definitions;
    let (first, last) = deletion.old;
    // An import is not a definition, so removing only imports removes lines.
    if deletion.symbols.iter().all(|(_, kind)| kind == "import") {
        // The lines on both sides of the removal belong to one symbol: it changed.
        let around = index
            .at(&Location {
                file: file.to_owned(),
                start: deletion.after.max(1),
                end: deletion.after + 1,
            })
            .into_iter()
            .filter(|&id| {
                let span = &definitions[id].location;
                span.start <= deletion.after && deletion.after < span.end
            })
            .min_by_key(|&id| {
                let span = &definitions[id].location;
                span.end - span.start
            });
        match around {
            Some(id) => {
                if seeds.add(id, false) {
                    let mut value = node(&definitions[id]);
                    value["changed"] =
                        json!(format!("{file}: lines removed after {}", deletion.after));
                    section.push(
                        format!(
                            "  {} · lines removed after {file}:{}",
                            label(&definitions[id]),
                            deletion.after
                        ),
                        value,
                    );
                }
            }
            None => section.push(
                format!("  {file} · lines {first}-{last} removed between symbols · impact unknown"),
                json!({"file": file, "removed": [first, last], "note": "impact unknown"}),
            ),
        }
        return;
    }
    let mut imports = false;
    for (position, (name, kind)) in deletion.symbols.iter().enumerate() {
        if kind == "import" {
            imports = true;
            continue;
        }
        section.push(
            format!("  {name} [{kind}] · deleted from {file} (committed lines {first}-{last})"),
            json!({"file": file, "deleted": name, "kind": kind, "removed": [first, last]}),
        );
        // The removed definition and its members, as restored in the rebuilt index.
        let ids: Vec<usize> = deletion
            .removed
            .iter()
            .zip(restored)
            .filter(|((owner, _), _)| *owner == position)
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        let short = short_name(name);
        let removal = Removal {
            name,
            short,
            member: is_member(kind),
        };
        follow(
            index,
            removals.rebuilt.as_ref().map(|(rebuilt, _)| rebuilt),
            &ids,
            &removals.searches[short],
            &removal,
            seeds,
            section,
        );
    }
    if imports {
        section.push(
            format!("  {file} · code that used the imports removed with them is not traced"),
            json!({"file": file, "removed": [first, last], "note": "imports not traced"}),
        );
    }
}

/// A symbol a change removed, as `affected` follows it.
struct Removal<'a> {
    /// Its name within its file, as the deletion lists it.
    name: &'a str,
    /// The name code uses for it.
    short: &'a str,
    /// Whether it was a method or other member, which a value can reach with `.`.
    member: bool,
}

/// Whether a definition of this kind is a member, which a value or type can
/// reach with `.` or `::`.
fn is_member(kind: &str) -> bool {
    matches!(
        kind,
        "method"
            | "rpc"
            | "query"
            | "mutation"
            | "subscription"
            | "endpoint"
            | "channel"
            | "operation"
            | "message"
    ) || kind.starts_with("associated")
}

/// How surely a remaining line references a removed symbol.
#[derive(Clone, Copy, PartialEq)]
enum Doubt {
    Certain,
    Ambiguous,
    NameOnly,
}

/// Seeds the code that still references a removed symbol, restored as `ids`
/// in the `rebuilt` index. A link that resolves to it is certain, and an
/// ambiguous one is possible. A remaining mention of its name does not count
/// when it resolves to or declares another definition, or when, in Rust, it is
/// plainly a field, binding, comment or other path. Any other mention is a
/// possible reference, because the index cannot place it.
fn follow(
    index: &Index,
    rebuilt: Option<&Index>,
    ids: &[usize],
    search: &Mentions,
    removed: &Removal,
    seeds: &mut Seeds,
    section: &mut Section,
) {
    let definitions = &index.definitions;
    let Removal {
        name,
        short,
        member,
    } = *removed;
    let named = |definition: &Definition| short_name(crate::map::name(definition)) == short;
    let shown = match rebuilt.zip(ids.first()) {
        Some((rebuilt, &id)) => {
            let definition = &rebuilt.definitions[id];
            if definition.qualified.starts_with(&definition.location.file) {
                definition.qualified.clone()
            } else {
                crate::map::name(definition).to_owned()
            }
        }
        None => name.to_owned(),
    };

    // Lines that link to the restored symbol: certain unless every link is ambiguous.
    let mut found = BTreeMap::<(&str, usize), Doubt>::new();
    for edge in rebuilt
        .into_iter()
        .flat_map(|rebuilt| ids.iter().flat_map(|&id| rebuilt.incoming(id)))
    {
        let doubt = if edge.inferred {
            Doubt::Ambiguous
        } else {
            Doubt::Certain
        };
        let entry = found
            .entry((edge.location.file.as_str(), edge.location.start))
            .or_insert(doubt);
        if doubt == Doubt::Certain {
            *entry = doubt;
        }
    }

    // The remaining mentions of its name.
    let resolving = rebuilt.unwrap_or(index);
    let lines: HashSet<(&str, usize)> = search
        .lines
        .iter()
        .map(|mention| (mention.file.as_str(), mention.line))
        .collect();
    // A path into the standard library names none of the workspace's items,
    // unless the workspace defines a module or crate of that name, such as `mod core;`.
    let standard: Vec<&str> = STANDARD
        .into_iter()
        .filter(|root| {
            !resolving.definitions.iter().any(|definition| {
                short_name(crate::map::name(definition)) == *root
                    || definition
                        .qualified
                        .strip_prefix(root)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
            })
        })
        .collect();
    // Members of the same name are tied through a trait, as an implementation
    // is to the trait item it implements, so for a removed member a link to or
    // declaration of one proves nothing when either belongs to a trait. A
    // removed member that could not be restored may belong to one.
    let traits: HashSet<&str> = resolving
        .definitions
        .iter()
        .filter(|definition| definition.kind == "trait")
        .map(|definition| definition.qualified.as_str())
        .collect();
    let in_trait = |definition: &Definition| {
        definition
            .qualified
            .rsplit_once("::")
            .is_some_and(|(owner, _)| traits.contains(owner))
    };
    let trait_member = member
        && rebuilt.is_none_or(|rebuilt| {
            ids.is_empty() || ids.iter().any(|&id| in_trait(&rebuilt.definitions[id]))
        });
    let tied = |definition: &Definition| {
        member && is_member(&definition.kind) && (trait_member || in_trait(definition))
    };
    // A certain link from a mention line to another definition of that name.
    // The index can bind a bare name inside a method to that method, which Rust
    // does not, so a link to a method only counts for a removed member.
    let mut other = HashMap::<(&str, usize), String>::new();
    for edge in &resolving.edges {
        let at = (edge.location.file.as_str(), edge.location.start);
        let target = &resolving.definitions[edge.to];
        if !edge.inferred
            && !ids.contains(&edge.to)
            && lines.contains(&at)
            && named(target)
            && (member || target.kind != "method")
            && !tied(target)
        {
            other.entry(at).or_insert_with(|| label(target));
        }
    }
    let mut elsewhere = Vec::new();
    for mention in &search.lines {
        let at = (mention.file.as_str(), mention.line);
        if found.contains_key(&at) {
            continue;
        }
        let rust = mention.file.ends_with(".rs");
        let occurrences: Vec<usize> = whole_words(&mention.text, short).collect();
        // Links carry a line, not a column, so a link to another definition
        // explains a line only where the name appears once. Outside Rust, the
        // index links only the bare name, so a link says nothing about
        // `module.name` on the same line.
        let attribute = !rust && occurrences.iter().any(|&at| after_dot(&mention.text[..at]));
        if occurrences.len() == 1
            && !attribute
            && let Some(target) = other.get(&at)
        {
            elsewhere.push(target.clone());
            continue;
        }
        // A declaration of another definition explains its own name only.
        let declared = defs_at_line(index, &mention.file, mention.line)
            .into_iter()
            .find(|&id| definitions[id].declaration == mention.line && named(&definitions[id]));
        if occurrences.len() == 1
            && let Some(id) = declared
            && !tied(&definitions[id])
        {
            elsewhere.push(label(&definitions[id]));
            continue;
        }
        if rust {
            // The paths parsed on the line, macro bodies included where the
            // rebuilt index read them. A `use` resolves without following
            // re-exports, so it never shows a path to be another item.
            let paths = rebuilt
                .and_then(|rebuilt| rebuilt.rust_paths_at(&mention.file, mention.line))
                .or_else(|| index.rust_paths_at(&mention.file, mention.line))
                .unwrap_or_default();
            let paths: Vec<&[String]> = paths
                .into_iter()
                .filter(|(kind, _)| *kind != Kind::Import)
                .map(|(_, path)| path)
                .collect();
            if plainly_not_a_reference(&mention.text, short, member, &paths, &standard) {
                continue;
            }
        }
        found.insert(at, Doubt::NameOnly);
    }

    let mut referenced = false;
    let mut outside = Vec::new();
    for ((path, line), doubt) in found {
        let enclosing = defs_at_line(index, path, line)
            .into_iter()
            .min_by_key(|&id| {
                let span = &definitions[id].location;
                span.end - span.start
            });
        let possible = doubt != Doubt::Certain;
        let (verb, reason) = match doubt {
            Doubt::Certain => ("still references", ""),
            Doubt::Ambiguous => ("possibly references", " (ambiguous link)"),
            Doubt::NameOnly => ("possibly references", " (name match only)"),
        };
        let Some(id) = enclosing else {
            // Text outside every definition, such as documentation, is listed
            // in one line. A link from file scope, such as a `use`, is a reference.
            if doubt == Doubt::NameOnly {
                outside.push(format!("{path}:{line}"));
            } else {
                referenced = true;
                section.push(
                    format!("  {path}:{line} · file scope {verb} deleted {short}{reason}"),
                    json!({"file": path, "line": line, "references_deleted": name, "possible": possible, "note": "file scope"}),
                );
            }
            continue;
        };
        referenced = true;
        if seeds.add(id, possible) {
            let mut value = node(&definitions[id]);
            value["references_deleted"] = json!(name);
            value["changed"] = json!(format!("{path}:{line}"));
            value["possible"] = json!(possible);
            section.push(
                format!(
                    "  {} · {verb} deleted {short} at {path}:{line}{reason}",
                    label(&definitions[id])
                ),
                value,
            );
        }
    }
    if let Some(first) = outside.first() {
        section.push(
            format!(
                "  {} of {short} outside indexed definitions, such as {first} · not followed",
                plural(outside.len(), "mention")
            ),
            json!({"deleted": name, "note": "mentions outside definitions", "count": outside.len(), "first": first}),
        );
    }
    if !referenced {
        let mut text = format!("  no remaining references to {shown} found");
        // Mentions outside definitions, such as a `macro_rules!` body, were not read.
        if !outside.is_empty() {
            text.push_str(" inside indexed definitions");
        }
        if let Some(first) = elsewhere.first() {
            text.push_str(&format!(
                " · {} resolve to other definitions, such as {first}",
                plural(elsewhere.len(), "mention")
            ));
        }
        section.push(
            text,
            json!({"deleted": name, "note": "no remaining references", "elsewhere": elsewhere.len(), "outside": outside.len()}),
        );
    }
    if search.capped {
        section.push(
            format!(
                "  name search stopped after {MENTIONS} matches; later mentions of {short} were not checked"
            ),
            json!({"deleted": name, "note": "name search capped", "limit": MENTIONS}),
        );
    }
}

/// Whether no whole-word `name` on a line of Rust can be a path to a removed
/// item. Each must be a field or method after `.` (unless the item was a
/// member), a field, parameter or binding name before a single `:`, a `let`
/// binding, part of a `//` comment that is not documentation, or the end of a
/// path the parser recorded on the line that starts at one of the `standard`
/// library crates. Any other qualified path stays, because resolution can miss
/// one that reaches the item, such as `T::name` or a path through a type alias.
/// So does a name inside a string, which a format string such as `"{name:?}"`
/// can capture.
fn plainly_not_a_reference(
    text: &str,
    name: &str,
    member: bool,
    paths: &[&[String]],
    standard: &[&str],
) -> bool {
    let comment = plain_comment(text);
    let standard_root = |segment: &str| standard.contains(&segment);
    let standard = paths.iter().any(|path| {
        path.len() > 1 && path.last().is_some_and(|last| last == name) && standard_root(&path[0])
    });
    whole_words(text, name).all(|at| {
        if comment.is_some_and(|start| at > start) {
            return true;
        }
        if in_string(text, at) {
            return false;
        }
        let before = text[..at].trim_end();
        let after = text[at + name.len()..].trim_start();
        (after_dot(before) && !member)
            || (after.starts_with(':') && !after.starts_with("::"))
            || binding(before, name, after)
            || (standard && path_root(before).is_some_and(standard_root))
    })
}

/// Whether byte `at` of a line of Rust falls inside a string literal that
/// opens on that line.
fn in_string(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let mut inside = false;
    let mut index = 0;
    while index < at {
        match bytes[index] {
            b'\\' if inside => index += 1,
            b'"' => inside = !inside,
            // A character literal such as '"' or '\"' does not open a string.
            b'\'' if !inside => {
                if bytes.get(index + 2) == Some(&b'\'') {
                    index += 2;
                } else if bytes.get(index + 1) == Some(&b'\\')
                    && bytes.get(index + 3) == Some(&b'\'')
                {
                    index += 3;
                }
            }
            _ => {}
        }
        index += 1;
    }
    inside
}

/// The standard library crates.
const STANDARD: [&str; 3] = ["std", "core", "alloc"];

/// The first segment of the path that the text before a name ends with, such
/// as `std` for `std::env::` or `::std::env::`.
fn path_root(before: &str) -> Option<&str> {
    let start = before
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':')
        .len();
    let path = &before[start..];
    path.ends_with("::")
        .then(|| path.trim_start_matches("::").split("::").next())
        .flatten()
}

/// Whether the text before a name ends with a single `.`, as in `value.name`.
fn after_dot(before: &str) -> bool {
    let before = before.trim_end();
    before.ends_with('.') && !before.ends_with("..")
}

/// Where a `//` comment starts on a line of Rust, unless it is documentation,
/// which can hold a compiled example, or a quote before it could make it part
/// of a string.
fn plain_comment(text: &str) -> Option<usize> {
    let start = text.find("//")?;
    if text[..start].contains(['"', '\'']) {
        return None;
    }
    let rest = &text[start..];
    let documentation =
        (rest.starts_with("///") && !rest.starts_with("////")) || rest.starts_with("//!");
    (!documentation).then_some(start)
}

/// Whether a name follows `let` or `let mut` as a variable it binds. A name
/// that opens a path, tuple struct or struct pattern, as in `let Config { host }
/// = c;`, names a type, and so may a capitalized one, such as a unit struct
/// or constant matched by `let Marker = marker;`.
fn binding(before: &str, name: &str, after: &str) -> bool {
    let before = before.strip_suffix("mut").map_or(before, str::trim_end);
    before
        .strip_suffix("let")
        .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        && name.starts_with(|c: char| c.is_lowercase() || c == '_')
        && !after.starts_with(['(', '{'])
        && !after.starts_with("::")
}

#[inline]
pub fn defs_at_line(index: &Index, file: &str, line: usize) -> Vec<usize> {
    index.at(&Location {
        file: file.to_owned(),
        start: line,
        end: line,
    })
}

/// Whether `c` is an identifier character (`alphanumeric` or `_`).
#[inline]
pub fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offsets where `name` appears in `line` as a whole identifier.
pub fn whole_words<'a>(line: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    line.match_indices(name)
        .map(|(at, _)| at)
        .filter(move |&at| {
            !line[..at].chars().next_back().is_some_and(is_ident)
                && !line[at + name.len()..].chars().next().is_some_and(is_ident)
        })
}

/// Whether `word` appears in `line` as a whole identifier.
#[inline]
pub fn has_word(line: &str, word: &str) -> bool {
    whole_words(line, word).next().is_some()
}

#[inline]
pub fn file_name(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

#[inline]
pub fn file_dir(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(d, _)| d)
}

#[inline]
pub fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

#[inline]
pub fn strip_root<'a>(root: &str, file: &'a str) -> Option<&'a str> {
    if root.is_empty() {
        Some(file)
    } else {
        file.strip_prefix(root)?.strip_prefix('/')
    }
}

/// Whether `file` starts with `dir_slash` or contains `/{dir_slash}`.
#[inline]
pub fn has_dir_segment(file: &str, dir_slash: &str) -> bool {
    file.starts_with(dir_slash)
        || file
            .match_indices(dir_slash)
            .any(|(at, _)| at > 0 && file.as_bytes()[at - 1] == b'/')
}

#[inline]
fn read_source(workspace: &Workspace, file: &str) -> Option<String> {
    justless_core::text::read_regular_to_string(&workspace.source_path(file).ok()?).ok()
}

/// Lines a name search stops at.
const MENTIONS: usize = 256;

/// Lines of indexed text that name a removed symbol.
struct Mentions {
    lines: Vec<Mention>,
    /// Whether the search stopped at `MENTIONS` lines.
    capped: bool,
}

struct Mention {
    file: String,
    line: usize,
    text: String,
}

/// Lines in indexed files that mention `name` as a whole identifier.
fn mentions(workspace: &Workspace, index: &Index, name: &str) -> Mentions {
    let fingerprint = crate::index::Fingerprint::new(name);
    let mut lines = Vec::new();
    for (file, candidate) in &index.fingerprints {
        if !candidate.includes(fingerprint) {
            continue;
        }
        let Some(text) = read_source(workspace, file) else {
            continue;
        };
        for (offset, line) in text.lines().enumerate() {
            if has_word(line, name) {
                if lines.len() == MENTIONS {
                    return Mentions {
                        lines,
                        capped: true,
                    };
                }
                lines.push(Mention {
                    file: file.clone(),
                    line: offset + 1,
                    text: line.to_owned(),
                });
            }
        }
    }
    Mentions {
        lines,
        capped: false,
    }
}

/// Symbols touched by the current changes: the innermost definition around each
/// changed range, and any definition whose declaration line changed.
fn changed(workspace: &Workspace, index: &Index, since: &Since) -> Result<(Seeds, Section)> {
    Ok(seeded(workspace, index, &changes(workspace, index, since)?))
}

/// [`changed`] over a change set the caller already collected.
pub fn changed_in(
    workspace: &Workspace,
    index: &Index,
    changes: &[(String, Change)],
) -> (Vec<usize>, Section) {
    let (seeds, section) = seeded(workspace, index, changes);
    (seeds.all.into_iter().collect(), section)
}

/// [`changed_in`], keeping which seeds are only possibly affected.
fn seeded(workspace: &Workspace, index: &Index, changes: &[(String, Change)]) -> (Seeds, Section) {
    let definitions = &index.definitions;
    let mut seeds = Seeds::default();
    let mut section = Section::new("changed", String::new(), 4);
    let removals = removals(workspace, index, changes);
    let mut next = 0;
    for (file, change) in changes {
        let ranges = match change {
            Change::Ranges(ranges) => ranges,
            Change::Deleted(deletions) => {
                for deletion in deletions {
                    let count = deletion.removed.len();
                    let restored = removals
                        .rebuilt
                        .as_ref()
                        .map_or(&[][..], |(_, ids)| &ids[next..next + count]);
                    next += count;
                    deleted(
                        index,
                        &removals,
                        restored,
                        file,
                        deletion,
                        &mut seeds,
                        &mut section,
                    );
                }
                continue;
            }
            other => {
                let reason = match other {
                    Change::Unindexed => "not indexed",
                    Change::StagedDiffers => "working tree differs from staged source",
                    Change::FileLevel(what) | Change::Origin(what) => what,
                    Change::Empty | Change::Ranges(_) | Change::Deleted(_) => "empty after changes",
                };
                section.push(
                    format!("  {file} · {reason}"),
                    json!({"file": file, "note": reason}),
                );
                continue;
            }
        };
        for &(start, end) in ranges {
            let overlapping = index.at(&Location {
                file: file.clone(),
                start,
                end,
            });
            let picked: Vec<usize> = overlapping
                .iter()
                .copied()
                .filter(|&id| {
                    let span = &definitions[id].location;
                    let declared = (start..=end).contains(&definitions[id].declaration);
                    let innermost = !overlapping.iter().any(|&other| {
                        let inner = &definitions[other].location;
                        inner != span && span.start <= inner.start && inner.end <= span.end
                    });
                    declared || innermost
                })
                .collect();
            if picked.is_empty() {
                section.push(
                    format!("  {file}:{start}-{end} · no enclosing indexed symbol"),
                    json!({"file": file, "start": start, "end": end, "note": "no enclosing indexed symbol"}),
                );
            }
            for id in picked {
                if seeds.add(id, false) {
                    let mut value = node(&definitions[id]);
                    value["changed"] = json!(format!("{file}:{start}-{end}"));
                    section.push(
                        format!(
                            "  {} · changed {file}:{start}-{end}",
                            label(&definitions[id])
                        ),
                        value,
                    );
                }
            }
        }
    }
    section.title = format!("Changed · {}", plural(seeds.all.len(), "symbol"));
    (seeds, section)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dependent<'a> {
    Symbol(usize),
    /// A file-scope reference, such as a Rust `use` outside any item.
    Scope(&'a str),
}

pub struct Reach<'a> {
    pub dependent: Dependent<'a>,
    pub edge: &'a Edge,
    /// The symbol this dependent links to, one hop nearer the target.
    pub via: usize,
    /// Whether any link on the way is inferred.
    pub possible: bool,
}

pub struct Walk<'a> {
    pub levels: Vec<Vec<Reach<'a>>>,
    /// Distinct dependents one hop past the depth limit.
    pub beyond: usize,
    /// Symbols with more new dependents than the fan-out cap, and how many they had.
    pub fanned: Vec<(usize, usize)>,
    /// Whether the walk stopped at `MAX_REACHED`.
    pub full: bool,
}

/// Links into `id` from other symbols, and from file scopes in other files.
/// A file scope in the defining file is an `impl` header or similar, not a user.
fn links_into(index: &Index, id: usize) -> impl Iterator<Item = &Edge> {
    let file = &index.definitions[id].location.file;
    index.incoming(id).filter(move |edge| match edge.from {
        Some(from) => from != id,
        None => edge.location.file != *file,
    })
}

/// Breadth-first over incoming links. Each dependent appears once, at its
/// shortest distance, through its most certain link, so cycles terminate.
pub fn walk<'a>(index: &'a Index, seeds: &[usize], depth: usize) -> Walk<'a> {
    walk_from_excluding(
        index,
        seeds,
        &BTreeSet::new(),
        &BTreeSet::new(),
        depth,
        false,
    )
}

/// Like [`walk`], also bridging Rust external-trait `impl ExternalTrait for LocalType`
/// methods (`index.is_external_trait_impl`) to references of `LocalType` as `possible`
/// dependents (for `affected` and `review`, while letting `test --affected` keep its
/// own explicit implicit-trait rationale).
pub(crate) fn walk_with_external_traits<'a>(
    index: &'a Index,
    seeds: &[usize],
    depth: usize,
) -> Walk<'a> {
    walk_from_excluding(
        index,
        seeds,
        &BTreeSet::new(),
        &BTreeSet::new(),
        depth,
        true,
    )
}

/// When `method_id` is a Rust method inside `impl ExternalTrait for LocalType`
/// (`index.is_external_trait_impl(method_id)`), resolves the local concrete
/// target type (`struct`, `enum`, or `union`) so blast-radius and test walks
/// can bridge through references to `LocalType` without ever bridging inherent
/// methods or local-trait impls.
pub(crate) fn resolve_external_trait_impl_target(index: &Index, method_id: usize) -> Option<usize> {
    if !index.is_external_trait_impl(method_id) {
        return None;
    }
    let def = index.definitions.get(method_id)?;
    let (type_prefix, _) = def.qualified.rsplit_once("::")?;
    let type_short = type_prefix.rsplit("::").next().unwrap_or(type_prefix);
    let is_concrete_type =
        |cand: &Definition| matches!(cand.kind.as_str(), "struct" | "enum" | "union");

    // 1. Exact qualified match in the same file as the `impl` block.
    if let Some(tid) = index
        .at(&Location {
            file: def.location.file.clone(),
            start: 1,
            end: usize::MAX,
        })
        .into_iter()
        .find(|&cand| {
            let cdef = &index.definitions[cand];
            cdef.qualified == type_prefix && is_concrete_type(cdef)
        })
    {
        return Some(tid);
    }

    // 2. Exact qualified match anywhere in the index.
    if let Some((tid, _)) = index
        .definitions
        .iter()
        .enumerate()
        .find(|(_, cdef)| cdef.qualified == type_prefix && is_concrete_type(cdef))
    {
        return Some(tid);
    }

    // 3. Cross-module `impl ExternalTrait for ImportedType`: find the concrete
    //    type referenced at file scope on the nearest preceding `impl` header.
    let mut best_line = 0usize;
    let mut best_matches = Vec::<usize>::new();
    for edge in &index.edges {
        if edge.from.is_some()
            || edge.kind != Kind::Reference
            || edge.location.file != def.location.file
            || edge.location.start > def.declaration
        {
            continue;
        }
        let cdef = &index.definitions[edge.to];
        if !is_concrete_type(cdef) || cdef.qualified.rsplit("::").next() != Some(type_short) {
            continue;
        }
        if edge.location.start > best_line {
            best_line = edge.location.start;
            best_matches.clear();
            best_matches.push(edge.to);
        } else if edge.location.start == best_line && !best_matches.contains(&edge.to) {
            best_matches.push(edge.to);
        }
    }
    if best_matches.len() == 1 {
        return Some(best_matches[0]);
    }

    // 4. Fallback for `use crate::foo::RealType as Alias; impl Ext for Alias`:
    //    if the nearest preceding file-scope `Kind::Reference` line in the
    //    same file references a unique concrete type, resolve to it.
    let mut alias_line = 0usize;
    let mut alias_matches = Vec::<usize>::new();
    for edge in &index.edges {
        if edge.from.is_some()
            || edge.kind != Kind::Reference
            || edge.location.file != def.location.file
            || edge.location.start > def.declaration
        {
            continue;
        }
        let cdef = &index.definitions[edge.to];
        if !is_concrete_type(cdef) {
            continue;
        }
        if edge.location.start > alias_line {
            alias_line = edge.location.start;
            alias_matches.clear();
            alias_matches.push(edge.to);
        } else if edge.location.start == alias_line && !alias_matches.contains(&edge.to) {
            alias_matches.push(edge.to);
        }
    }
    (alias_matches.len() == 1).then(|| alias_matches[0])
}

/// Breadth-first reverse walk pre-ignoring internal file scopes (such as
/// backing submodule files when seeding from a file-backed Rust `pub mod`).
fn walk_from_excluding<'a>(
    index: &'a Index,
    seeds: &[usize],
    possible: &BTreeSet<usize>,
    ignored_scopes: &BTreeSet<String>,
    depth: usize,
    bridge_external_trait_impls: bool,
) -> Walk<'a> {
    let definitions = &index.definitions;
    let dependent = |edge: &'a Edge| match edge.from {
        Some(from) => Dependent::Symbol(from),
        None => Dependent::Scope(&edge.location.file),
    };
    let mut seen_symbols = HashSet::<usize>::with_capacity(seeds.len().max(16));
    let mut seen_scopes = HashSet::<&'a str>::new();
    for file in ignored_scopes {
        if let Some((key, _)) = index.files.get_key_value(file) {
            seen_scopes.insert(key.as_str());
        }
    }
    let has_possible = !possible.is_empty();
    // Frontier tuple: `(symbol_id, path_is_possible, expand_outgoing_trait_dispatch)`.
    // Outgoing trait-dispatch edges (`Trait::method -> Concrete::method`) are
    // followed ONLY from edited/targeted trait or trait-method seeds — never
    // bounced across sibling `impl Trait for OtherType` methods when walking up
    // from one concrete implementation.
    let mut frontier: Vec<(usize, bool, bool)> = Vec::with_capacity(seeds.len());
    for &id in seeds {
        if seen_symbols.insert(id) {
            let is_poss = has_possible && possible.contains(&id);
            let is_trait_method = parent_rust_trait(index, id).is_some();
            frontier.push((id, is_poss, is_trait_method));
        }
    }
    // A Rust `trait` seed also exposes its direct trait methods so callers of
    // `Trait::method` and concrete `impl Trait for Concrete` methods are traced
    // at hop 1 without reporting the trait's own nested methods as dependents.
    for &id in seeds {
        if definitions[id].kind == "trait" && definitions[id].location.file.ends_with(".rs") {
            let is_poss = has_possible && possible.contains(&id);
            for tm_id in rust_trait_methods(index, id) {
                if seen_symbols.insert(tm_id) {
                    frontier.push((tm_id, is_poss, true));
                }
            }
        }
    }
    let seed_count = seen_symbols.len();
    let mut bridged_types = HashSet::<usize>::new();
    let mut data_orm_types = HashSet::<usize>::new();
    let mut levels = Vec::new();
    let mut fanned = Vec::new();
    let mut full = false;
    // Reuse scratch buffers across frontier nodes and BFS levels to avoid
    // repeated heap allocations on large graphs.
    let mut links = HashMap::<Dependent<'a>, (&'a Edge, usize, bool)>::new();
    let mut links_buf = Vec::<(Dependent<'a>, (&'a Edge, usize, bool))>::new();
    let mut next = HashMap::<Dependent<'a>, Reach<'a>>::new();

    for _ in 0..depth {
        next.clear();
        for &(id, possible, expand_trait_dispatch) in &frontier {
            // One link per new dependent, the most certain and then the first.
            links.clear();
            let mut consider = |key: Dependent<'a>, edge: &'a Edge, via: usize, poss: bool| {
                let already_seen = match key {
                    Dependent::Symbol(sym) => seen_symbols.contains(&sym),
                    Dependent::Scope(scope) => seen_scopes.contains(scope),
                };
                if already_seen {
                    return;
                }
                let link = links.entry(key).or_insert((edge, via, poss));
                if (poss, &edge.location) < (link.2, &link.0.location) {
                    *link = (edge, via, poss);
                }
            };
            let id_in_schema = index.is_schema_file(&definitions[id].location.file)
                && definitions[id].kind != "file";
            for edge in links_into(index, id) {
                if id_in_schema
                    && edge.kind == Kind::Data
                    && let Some(from) = edge.from
                    && crate::index::is_type_like(&definitions[from].kind)
                {
                    data_orm_types.insert(from);
                }
                consider(dependent(edge), edge, id, possible || edge.inferred);
            }
            if data_orm_types.contains(&id) {
                for member in index.owned_type_members(id) {
                    for edge in links_into(index, member) {
                        if edge.from == Some(id) || edge.from == Some(member) {
                            continue;
                        }
                        consider(dependent(edge), edge, member, possible || edge.inferred);
                    }
                }
            }
            if expand_trait_dispatch {
                for edge in index.outgoing(id) {
                    if is_trait_dispatch_edge(index, edge) {
                        consider(
                            Dependent::Symbol(edge.to),
                            edge,
                            id,
                            possible || edge.inferred,
                        );
                    }
                }
            }
            for edge in index.outgoing(id) {
                if index.is_c_cpp_header_impl_edge(edge) {
                    consider(
                        Dependent::Symbol(edge.to),
                        edge,
                        id,
                        possible || edge.inferred,
                    );
                }
            }
            if bridge_external_trait_impls
                && let Some(target_type) = resolve_external_trait_impl_target(index, id)
                && !seen_symbols.contains(&target_type)
                && bridged_types.insert(target_type)
            {
                let impl_file = definitions[id].location.file.as_str();
                for edge in links_into(index, target_type) {
                    if edge.from.is_none() && edge.location.file == impl_file {
                        continue;
                    }
                    consider(dependent(edge), edge, target_type, true);
                }
            }
            if links.is_empty() {
                continue;
            }
            links_buf.clear();
            links_buf.extend(links.drain());
            if links_buf.len() > FAN_OUT {
                links_buf.sort_unstable_by(|(ka, (ea, _, pa)), (kb, (eb, _, pb))| {
                    (*pa, &ea.location, *ka).cmp(&(*pb, &eb.location, *kb))
                });
                fanned.push((id, links_buf.len()));
                links_buf.truncate(FAN_OUT);
            }
            for &(key, (edge, via, reach_possible)) in &links_buf {
                let reach = Reach {
                    dependent: key,
                    edge,
                    via,
                    possible: reach_possible,
                };
                if next.get(&key).is_none_or(|current| {
                    (reach.possible, &reach.edge.location)
                        < (current.possible, &current.edge.location)
                }) {
                    next.insert(key, reach);
                }
            }
        }
        let mut level: Vec<Reach> = next.drain().map(|(_, reach)| reach).collect();
        level.sort_unstable_by(|a, b| {
            let place = |reach: &Reach<'a>| match reach.dependent {
                Dependent::Symbol(id) => (false, &definitions[id].location),
                Dependent::Scope(_) => (true, &reach.edge.location),
            };
            (a.possible, place(a), a.dependent).cmp(&(b.possible, place(b), b.dependent))
        });
        if level.is_empty() {
            frontier.clear();
            break;
        }
        let seen_total = seen_symbols.len() + seen_scopes.len();
        let room = MAX_REACHED.saturating_sub(seen_total.saturating_sub(seed_count));
        if level.len() > room {
            full = true;
            level.truncate(room);
        }
        frontier.clear();
        for reach in &level {
            match reach.dependent {
                Dependent::Symbol(id) => {
                    seen_symbols.insert(id);
                    frontier.push((id, reach.possible, false));
                }
                Dependent::Scope(scope) => {
                    seen_scopes.insert(scope);
                }
            }
        }
        levels.push(level);
        if frontier.is_empty() || full {
            break;
        }
    }
    let mut beyond = HashSet::new();
    if !full {
        for &(id, _, expand_trait_dispatch) in &frontier {
            let mut note = |key: Dependent<'a>| {
                let already_seen = match key {
                    Dependent::Symbol(sym) => seen_symbols.contains(&sym),
                    Dependent::Scope(scope) => seen_scopes.contains(scope),
                };
                if !already_seen {
                    beyond.insert(key);
                }
            };
            for edge in links_into(index, id) {
                note(dependent(edge));
            }
            if data_orm_types.contains(&id) {
                for member in index.owned_type_members(id) {
                    for edge in links_into(index, member) {
                        if edge.from == Some(id) || edge.from == Some(member) {
                            continue;
                        }
                        note(dependent(edge));
                    }
                }
            }
            if expand_trait_dispatch {
                for edge in index.outgoing(id) {
                    if is_trait_dispatch_edge(index, edge) {
                        note(Dependent::Symbol(edge.to));
                    }
                }
            }
            for edge in index.outgoing(id) {
                if index.is_c_cpp_header_impl_edge(edge) {
                    note(Dependent::Symbol(edge.to));
                }
            }
            if bridge_external_trait_impls
                && let Some(target_type) = resolve_external_trait_impl_target(index, id)
                && !seen_symbols.contains(&target_type)
                && !bridged_types.contains(&target_type)
            {
                let impl_file = definitions[id].location.file.as_str();
                for edge in links_into(index, target_type) {
                    if edge.from.is_none() && edge.location.file == impl_file {
                        continue;
                    }
                    note(dependent(edge));
                }
            }
        }
    }
    Walk {
        levels,
        beyond: beyond.len(),
        fanned,
        full,
    }
}

#[derive(Debug)]
struct TestFileHit {
    hops: usize,
    possible: bool,
    at: Location,
    note: Option<String>,
}

type TestFiles = BTreeMap<String, TestFileHit>;

/// Whether a file belongs to the JavaScript/TypeScript/component family.
pub fn is_js_file(file: &str) -> bool {
    Grammar::for_file(file).is_some_and(|grammar| grammar.family() == Grammar::JavaScript)
}

/// Whether `file` is a test file by either general or Deno naming conventions.
#[inline]
pub fn is_any_test_file(file: &str) -> bool {
    is_test_file(file) || is_deno_test_file(file)
}

/// Test definitions that reach a seed, from the walk and from call chains up to
/// eight hops regardless of `--depth`, plus Wave 1 indexed JS/TS (`describe`/
/// `it`/`test`) and Ruby RSpec (`describe`/`context`/`it`/`specify`) test
/// blocks, and test-convention files reached at file scope or conservatively
/// widened for barrel re-exports, dynamic imports, or shared configs.
fn tests(
    workspace: &Workspace,
    index: &Index,
    seeds: &[usize],
    possible: &BTreeSet<usize>,
    walk: &Walk<'_>,
) -> (Vec<(usize, usize, bool)>, TestFiles, Vec<String>) {
    let definitions = &index.definitions;
    let mut found = BTreeMap::<usize, (bool, usize)>::new();
    let mut keep = |id: usize, hops: usize, possible: bool| {
        let entry = found.entry(id).or_insert((possible, hops));
        *entry = (*entry).min((possible, hops));
    };
    for &seed in seeds {
        let doubtful = possible.contains(&seed);
        if definitions[seed].test {
            keep(seed, 0, doubtful);
        }
        for (id, hops, inferred) in index.related_tests(seed, 32) {
            keep(id, hops, inferred || doubtful);
        }
        // When a Rust `trait` or `Trait::method` is targeted/edited, also
        // trace tests reaching its concrete `impl Trait for Concrete` methods.
        let trait_methods: Vec<usize> = if definitions[seed].kind == "trait"
            && definitions[seed].location.file.ends_with(".rs")
        {
            rust_trait_methods(index, seed)
        } else if parent_rust_trait(index, seed).is_some() {
            vec![seed]
        } else {
            Vec::new()
        };
        for tm_id in trait_methods {
            if tm_id != seed {
                for (id, hops, inferred) in index.related_tests(tm_id, 32) {
                    keep(id, hops, inferred || doubtful);
                }
            }
            for edge in index.outgoing(tm_id) {
                if !is_trait_dispatch_edge(index, edge) {
                    continue;
                }
                let impl_id = edge.to;
                if definitions[impl_id].test {
                    keep(impl_id, 1, true);
                }
                for (id, hops, _) in index.related_tests(impl_id, 32) {
                    keep(id, hops + 1, true);
                }
            }
        }
    }
    for (offset, level) in walk.levels.iter().enumerate() {
        for reach in level {
            if let Dependent::Symbol(id) = reach.dependent
                && definitions[id].test
            {
                keep(id, offset + 1, reach.possible);
            }
        }
    }

    // Collect every reached symbol and file to drive JS/TS, Dart, and Ruby augmentations.
    let mut all_ids =
        Vec::with_capacity(seeds.len() + walk.levels.iter().map(Vec::len).sum::<usize>());
    let mut seen_ids = HashSet::with_capacity(all_ids.capacity());
    let walk_ids = walk
        .levels
        .iter()
        .flatten()
        .filter_map(|reach| match reach.dependent {
            Dependent::Symbol(id) => Some(id),
            Dependent::Scope(_) => None,
        });
    for id in seeds.iter().copied().chain(walk_ids) {
        if seen_ids.insert(id) {
            all_ids.push(id);
        }
    }

    let mut files = TestFiles::new();
    let insert_file = |files: &mut TestFiles, file: String, hit: TestFileHit| {
        let entry = files.entry(file).or_insert_with(|| TestFileHit {
            hops: hit.hops,
            possible: hit.possible,
            at: hit.at.clone(),
            note: hit.note.clone(),
        });
        if (hit.possible, hit.hops) < (entry.possible, entry.hops)
            || (entry.note.is_none() && hit.note.is_some())
        {
            *entry = hit;
        }
    };
    let insert_graph_hit = |files: &mut TestFiles, test_file: String, line: usize, why: String| {
        insert_file(
            files,
            test_file.clone(),
            TestFileHit {
                hops: 1,
                possible: false,
                at: Location {
                    file: test_file,
                    start: line,
                    end: line,
                },
                note: Some(why),
            },
        );
    };
    let files_of = |pred: fn(&str) -> bool| -> Vec<String> {
        all_ids
            .iter()
            .map(|&id| definitions[id].location.file.clone())
            .filter(|file| pred(file))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let mut extra_notes = Vec::new();

    // Ruby: match indexed RSpec `describe`/`context`/`it` blocks by subject
    // class/module and follow `require_relative`/`require` links.
    let ruby_files = files_of(|f| f.ends_with(".rb"));
    if !ruby_files.is_empty() {
        for (test_id, hops, inferred) in rspec_subject_tests(index, &all_ids) {
            keep(test_id, hops, inferred);
        }
        let ruby_graph = RubyGraph::build(workspace, index);
        for (spec_file, (line, why)) in ruby_graph.reach_from(&ruby_files).test_files {
            insert_graph_hit(&mut files, spec_file, line, why);
        }
        if ruby_files.iter().any(|file| is_shared_ruby_helper(file)) {
            extra_notes.push(
                "Shared Ruby test helper or config touched; run the full RSpec suite.".into(),
            );
        } else if let Some((loader_file, line, kind)) = ruby_graph.dynamic_loaders.first()
            && ruby_files.iter().any(|file| !file.ends_with("_spec.rb"))
        {
            extra_notes.push(format!(
                "Dynamic Ruby loading ({kind} at {loader_file}:{line}); additional specs may be affected."
            ));
        }
    }

    // JS/TS: follow barrel re-exports, static dynamic imports / require(), and
    // widen conservatively to full test files when reached through a barrel or
    // dynamic import (or note full-suite impact for shared configs / computed imports).
    let js_files = files_of(is_js_file);
    let mut widened_files = BTreeSet::<String>::new();
    if !js_files.is_empty() {
        let js_graph = JsGraph::build(workspace, index);
        let reach = js_graph.reach_from(index, &js_files);
        for (test_file, (line, why, widen_whole_file)) in reach.test_files {
            if widen_whole_file {
                widened_files.insert(test_file.clone());
            }
            insert_graph_hit(&mut files, test_file, line, why);
        }
        if let Some((barrel, importer, line, spec)) = reach.alias_barrels.first() {
            extra_notes.push(format!(
                "Barrel re-export {barrel} is imported via path alias '{spec}' at {importer}:{line}; run the full suite."
            ));
        }
        if let Some((barrel, line, spec)) = reach.unresolved_barrels.first() {
            extra_notes.push(format!(
                "Barrel {barrel}:{line} has unresolved re-export '{spec}'; run the full suite."
            ));
        }
        if let Some((importer, line, kind, target)) = reach.computed_hits.first() {
            extra_notes.push(format!(
                "Computed {kind} at {importer}:{line} may load {target}; run the full suite."
            ));
        }
        for file in &js_files {
            if is_shared_js_config_or_setup(file) {
                extra_notes.push(format!(
                    "Shared JS/TS test config or setup file {file} touched; run the full suite."
                ));
            } else if let Some(config) = config_reference(workspace, index, "", file) {
                extra_notes.push(format!(
                    "{file} is referenced by runner config {config}; run the full suite."
                ));
            }
        }
    }

    // Dart / Flutter: follow `package:` / relative `import`, `export`, and `part` links.
    let dart_files = files_of(|f| f.ends_with(".dart"));
    if !dart_files.is_empty() {
        let dart_graph = DartGraph::build(workspace, index);
        for (test_file, (line, why)) in dart_graph.reach_from(&dart_files).test_files {
            insert_graph_hit(&mut files, test_file, line, why);
        }
        if dart_files.iter().any(|file| is_shared_dart_helper(file)) {
            extra_notes.push(
                "Shared Dart/Flutter test helper or config touched; run the full test suite."
                    .into(),
            );
        } else if let Some((site, line)) = dart_graph.reflection_sites.first()
            && dart_files.iter().any(|file| !is_dart_test_path(file))
        {
            extra_notes.push(format!(
                "Dynamic Dart reflection (dart:mirrors at {site}:{line}); additional tests may be affected."
            ));
        }
    }

    // When a JS/TS test file is conservatively widened (barrel re-export or
    // dynamic import), report the whole test file instead of a partial subset
    // of its `it`/`describe` blocks.
    found.retain(|&id, _| !widened_files.contains(&definitions[id].location.file));

    let mut tests: Vec<_> = found
        .into_iter()
        .map(|(id, (possible, hops))| (id, hops, possible))
        .collect();
    tests.sort_by_key(|&(id, hops, possible)| (possible, hops, &definitions[id].location, id));
    let covered: HashSet<&str> = tests
        .iter()
        .map(|&(id, _, _)| definitions[id].location.file.as_str())
        .collect();
    let seed_files = seeds
        .iter()
        .map(|&id| (&definitions[id].location, 0, possible.contains(&id)));
    let reached = walk.levels.iter().enumerate().flat_map(|(offset, level)| {
        level
            .iter()
            .map(move |reach| (&reach.edge.location, offset + 1, reach.possible))
    });
    for (location, hops, possible) in seed_files.chain(reached) {
        let file = location.file.as_str();
        if is_any_test_file(file) && !covered.contains(file) {
            insert_file(
                &mut files,
                file.to_owned(),
                TestFileHit {
                    hops,
                    possible,
                    at: location.clone(),
                    note: None,
                },
            );
        }
    }
    extra_notes.sort();
    extra_notes.dedup();
    (tests, files, extra_notes)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Runner {
    Cargo,
    Nextest,
    Pytest,
    Js,
    Dart,
    Rspec,
    Go,
}

fn file_runner_command(
    workspace: &Workspace,
    index: &Index,
    file: &str,
) -> Option<(Runner, String, String)> {
    js_command(workspace, index, file)
        .map(|(p, f)| (Runner::Js, p, f))
        .or_else(|| dart_command(workspace, index, file).map(|(p, f)| (Runner::Dart, p, f)))
        .or_else(|| rspec_command(index, file).map(|(p, f)| (Runner::Rspec, p, f)))
}

/// Commands that run just the given tests, where the file layout makes the
/// runner and test name unambiguous. Returns the commands and how many
/// matching tests did not fit in them.
fn commands(
    workspace: &Workspace,
    index: &Index,
    tests: &[(usize, usize, bool)],
    files: &TestFiles,
) -> (Vec<String>, usize) {
    let mut ws_info = CargoWorkspaceInfo::load(workspace, index);
    let mut groups = BTreeMap::<(Runner, String), Vec<(String, bool)>>::new();
    let mut cargo_scoped = HashMap::<String, bool>::new();
    let mut push = |runner: Runner, prefix: String, filter: String, exact_safe: bool| {
        let filters = groups.entry((runner, prefix)).or_default();
        if !filters.iter().any(|(existing, _)| existing == &filter) {
            filters.push((filter, exact_safe));
        }
    };
    for &(id, _, _) in tests {
        let definition = &index.definitions[id];
        if let Some(cmd) = cargo_test_cmd(workspace, index, &mut ws_info, definition) {
            let runner = if cmd.nextest {
                Runner::Nextest
            } else {
                Runner::Cargo
            };
            if runner == Runner::Cargo {
                cargo_scoped
                    .entry(cmd.prefix.clone())
                    .and_modify(|scoped| *scoped |= cmd.scoped)
                    .or_insert(cmd.scoped);
            }
            push(runner, cmd.prefix, cmd.filter, cmd.exact_safe);
        } else if let Some(filter) = pytest(definition) {
            push(Runner::Pytest, "pytest".into(), filter, false);
        } else if let Some((prefix, filter)) = go(index, definition) {
            push(Runner::Go, prefix, filter, false);
        } else if let Some((runner, prefix, filter)) =
            file_runner_command(workspace, index, &definition.location.file)
        {
            push(runner, prefix, filter, false);
        }
    }
    for file in files.keys() {
        if let Some((runner, prefix, filter)) = file_runner_command(workspace, index, file) {
            push(runner, prefix, filter, false);
        }
    }
    let mut left = 0;
    let commands = groups
        .into_iter()
        .map(|((runner, prefix), mut entries)| {
            left += entries.len().saturating_sub(FILTERS);
            entries.truncate(FILTERS);
            let all_exact = entries.iter().all(|(_, exact_safe)| *exact_safe);
            let filters: Vec<String> = entries.into_iter().map(|(f, _)| f).collect();
            match runner {
                Runner::Cargo => {
                    let scoped = cargo_scoped.get(&prefix).copied().unwrap_or(false);
                    // Workspace packages (`-p <pkg>`), explicit manifests
                    // (`--manifest-path ...`), and multi-filter commands use
                    // `-- <filters> --exact` whenever safe; single-filter
                    // single-package root commands keep compact `cargo test <name>`.
                    let exact = all_exact && (scoped || filters.len() > 1);
                    format_cargo_command(false, &prefix, &filters, exact)
                }
                Runner::Nextest => format_cargo_command(true, &prefix, &filters, false),
                Runner::Pytest | Runner::Js | Runner::Dart | Runner::Rspec => {
                    format!("{prefix} {}", filters.join(" "))
                }
                Runner::Go if filters.len() == 1 => format!("{prefix} -run '^{}$'", filters[0]),
                Runner::Go => format!("{prefix} -run '^({})$'", filters.join("|")),
            }
        })
        .collect();
    (commands, left)
}

/// Suggests the unambiguous JS/TS runner command for a test file by inspecting
/// the nearest `package.json`, `bunfig.toml`, or `deno.json`/`deno.jsonc` above `file`.
fn js_command(workspace: &Workspace, index: &Index, file: &str) -> Option<(String, String)> {
    if !is_js_file(file) || !is_any_test_file(file) {
        return None;
    }
    for directory in Path::new(file).ancestors().skip(1) {
        let dir = directory.to_str()?;
        let has = |name: &str| index.files.contains_key(&join_rel(dir, name));
        let pkg_rel = join_rel(dir, "package.json");
        if index.files.contains_key(&pkg_rel)
            && let Ok(text) =
                justless_core::text::read_regular_to_string(&workspace.root.join(&pkg_rel))
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let listed = |tool: &str| {
                ["dependencies", "devDependencies"]
                    .iter()
                    .any(|key| json[key].get(tool).is_some())
            };
            let configured = |prefix: &str| {
                index
                    .files
                    .keys()
                    .any(|other| file_dir(other) == dir && file_name(other).starts_with(prefix))
            };
            let jest = listed("jest") || json.get("jest").is_some() || configured("jest.config.");
            let vitest = listed("vitest") || configured("vitest.config.");
            let script = json["scripts"]["test"].as_str().unwrap_or_default();
            let prefix = match (jest, vitest) {
                (true, true) => return None,
                (false, true) => "npx vitest run",
                (true, false) => "npx jest",
                (false, false) => {
                    if script.starts_with("bun test") {
                        "bun test"
                    } else if script.starts_with("node ") && script.contains("--test") {
                        "node --test"
                    } else if script.starts_with("playwright test") {
                        "npx playwright test"
                    } else if script.starts_with("deno test") {
                        "deno test"
                    } else if has("bunfig.toml") {
                        "bun test"
                    } else if has("deno.json") || has("deno.jsonc") {
                        "deno test"
                    } else {
                        return None;
                    }
                }
            };
            return Some((prefix.to_owned(), quote(file)));
        }
        if has("bunfig.toml") {
            return Some(("bun test".to_owned(), quote(file)));
        }
        if has("deno.json") || has("deno.jsonc") {
            return Some(("deno test".to_owned(), quote(file)));
        }
    }
    None
}

/// Suggests `flutter test` or `dart test` for a Dart/Flutter test file (`test/.../*_test.dart`).
fn dart_command(workspace: &Workspace, index: &Index, file: &str) -> Option<(String, String)> {
    if !is_dart_test_path(file) {
        return None;
    }
    for directory in Path::new(file).ancestors().skip(1) {
        let pubspec = join_rel(directory.to_str()?, "pubspec.yaml");
        if index.files.contains_key(&pubspec) {
            let prefix = if is_flutter_pubspec(workspace, &pubspec) {
                "flutter test"
            } else {
                "dart test"
            };
            return Some((prefix.to_owned(), quote(file)));
        }
    }
    None
}

/// Suggests `bundle exec rspec` or `rspec` for an RSpec file (`*_spec.rb`).
fn rspec_command(index: &Index, file: &str) -> Option<(String, String)> {
    if !file.ends_with("_spec.rb") {
        return None;
    }
    for directory in Path::new(file).ancestors().skip(1) {
        let dir = directory.to_str()?;
        if index.files.contains_key(&join_rel(dir, "Gemfile")) {
            return Some(("bundle exec rspec".to_owned(), quote(file)));
        }
        if index.files.contains_key(&join_rel(dir, ".rspec")) {
            return Some(("rspec".to_owned(), quote(file)));
        }
    }
    Some(("rspec".to_owned(), quote(file)))
}

/// A pytest node ID, which is the indexed qualified name, for test files that
/// pytest collects by default.
fn pytest(definition: &crate::index::Definition) -> Option<String> {
    let file = Path::new(&definition.location.file);
    if file.extension()? != "py" {
        return None;
    }
    let stem = file.file_stem()?.to_str()?;
    if !(stem.starts_with("test_") || stem.ends_with("_test")) {
        return None;
    }
    let parts: Vec<&str> = name(definition).split("::").collect();
    let collected = match parts.as_slice() {
        [_] => true,
        [class, _] => class.starts_with("Test"),
        _ => false,
    };
    collected.then(|| quote(&definition.qualified))
}

/// `go test` for the package directory of a `_test.go` file in a module rooted
/// at the workspace.
fn go(index: &Index, definition: &crate::index::Definition) -> Option<(String, String)> {
    let file = &definition.location.file;
    let test = name(definition);
    if !file.ends_with("_test.go") || !index.files.contains_key("go.mod") || test.contains("::") {
        return None;
    }
    if !test
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    let package = match Path::new(file).parent().and_then(Path::to_str) {
        Some("") | None => ".".to_owned(),
        Some(directory) => format!("./{directory}"),
    };
    Some((format!("go test {}", quote(&package)), test.to_owned()))
}

/// Quotes a shell word unless it is plainly safe.
fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./:=@%+,-".contains(&byte))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

// ---------------------------------------------------------------------------
// JS/TS barrel re-exports, dynamic imports, and Ruby RSpec / require graphs
// ---------------------------------------------------------------------------

const JS_CONFIG_PREFIXES: &[&str] = &[
    "jest.config.",
    "vitest.config.",
    "vite.config.",
    "playwright.config.",
];

/// Whether a JS/TS file is a shared test setup or runner configuration file.
pub fn is_shared_js_config_or_setup(file: &str) -> bool {
    let base = file_name(file);
    let stem = [
        ".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs", ".json", ".toml",
    ]
    .iter()
    .find_map(|ext| base.strip_suffix(ext))
    .unwrap_or(base);
    JS_CONFIG_PREFIXES.iter().any(|p| base.starts_with(p))
        || base.starts_with("jest.setup.")
        || base.starts_with("vitest.setup.")
        || base == "bunfig.toml"
        || matches!(
            stem,
            "setupTests"
                | "setup-tests"
                | "setup_tests"
                | "test-setup"
                | "test_setup"
                | "testSetup"
                | "global-setup"
                | "globalSetup"
                | "global-teardown"
                | "globalTeardown"
        )
}

/// Whether a Dart/Flutter file is a shared test harness, helper, or config file.
pub fn is_shared_dart_helper(file: &str) -> bool {
    let base = file_name(file);
    matches!(
        base,
        "pubspec.yaml"
            | "pubspec.lock"
            | "build.yaml"
            | "analysis_options.yaml"
            | "dart_test.yaml"
            | "flutter_test_config.dart"
            | "l10n.yaml"
            | "test_helper.dart"
            | "test_helpers.dart"
            | "test_setup.dart"
            | "setup_tests.dart"
    ) || (base.starts_with("build.") && base.ends_with(".yaml"))
        || (file.ends_with(".dart") && has_dir_segment(file, "test/support/"))
}

/// Whether a Ruby file is a shared RSpec/test helper or configuration file.
pub fn is_shared_ruby_helper(file: &str) -> bool {
    matches!(
        file_name(file),
        "spec_helper.rb"
            | "rails_helper.rb"
            | "test_helper.rb"
            | ".rspec"
            | "Gemfile"
            | "Gemfile.lock"
    ) || has_dir_segment(file, "spec/support/")
        || has_dir_segment(file, "test/support/")
}

#[derive(Clone, Debug)]
pub struct ModuleEdge {
    pub from: String,
    pub line: usize,
    pub kind: &'static str,
}

#[derive(Clone, Debug)]
pub struct ComputedImport {
    pub file: String,
    pub line: usize,
    pub prefix: Option<String>,
    pub kind: &'static str,
}

impl ComputedImport {
    pub fn matches(&self, changed_file: &str, runner_root: &str) -> bool {
        if !under(&self.file, runner_root) || !under(changed_file, runner_root) {
            return false;
        }
        match &self.prefix {
            Some(prefix) => changed_file.starts_with(prefix.as_str()),
            None => true,
        }
    }
}

const MAX_TSCONFIG_EXTENDS_DEPTH: usize = 8;

#[derive(Clone, Debug)]
struct JsPathRule {
    prefix: String,
    suffix: Option<String>,
    targets: Vec<String>,
    /// Workspace-relative directory of the config file declaring `paths`.
    origin_dir: String,
}

#[derive(Clone, Debug, Default)]
struct JsTsConfig {
    /// Workspace-relative directory of `compilerOptions.baseUrl`, when set.
    base_url_dir: Option<String>,
    /// Workspace-relative directory of the leaf `tsconfig.json` / `jsconfig.json`.
    leaf_dir: String,
    /// Path rules sorted exact-first, then longest wildcard prefix first.
    paths: Vec<JsPathRule>,
}

#[derive(Clone, Debug, Default)]
struct JsConfigs {
    /// Config directory (`""` for workspace root) -> `(is_tsconfig, parsed config)`.
    by_dir: BTreeMap<String, (bool, JsTsConfig)>,
}

impl JsConfigs {
    fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut configs = Self::default();
        for file in index.files.keys() {
            let name = file_name(file);
            if !matches!(name, "tsconfig.json" | "jsconfig.json") {
                continue;
            }
            let is_ts = name == "tsconfig.json";
            let dir = file_dir(file).to_owned();
            if !is_ts
                && configs
                    .by_dir
                    .get(&dir)
                    .is_some_and(|(existing_ts, _)| *existing_ts)
            {
                continue;
            }
            let mut visited = HashSet::new();
            if let Some(cfg) = load_js_ts_config(workspace, file, &dir, 0, &mut visited) {
                configs.by_dir.insert(dir, (is_ts, cfg));
            }
        }
        configs
    }

    fn config_for(&self, file: &str) -> Option<&JsTsConfig> {
        let dir = file_dir(file);
        self.by_dir
            .iter()
            .filter(|(cfg_dir, _)| under(dir, cfg_dir))
            .max_by_key(|(cfg_dir, _)| cfg_dir.len())
            .map(|(_, (_, cfg))| cfg)
    }

    fn matches_configured_path(&self, from_file: &str, spec: &str) -> bool {
        let Some(cfg) = self.config_for(from_file) else {
            return false;
        };
        cfg.paths
            .iter()
            .any(|rule| match_path_rule(rule, spec).is_some())
    }

    fn resolve(&self, index: &Index, from_file: &str, spec: &str) -> Option<String> {
        let cfg = self.config_for(from_file)?;
        for rule in &cfg.paths {
            let Some(mid) = match_path_rule(rule, spec) else {
                continue;
            };
            for target in &rule.targets {
                let expanded = if rule.suffix.is_some() {
                    target.replacen('*', mid, 1)
                } else {
                    target.clone()
                };
                if let Some(norm) = expand_tsconfig_target(cfg, rule, &expanded)
                    && let Some(resolved) = resolve_js_candidate_path(index, &norm)
                {
                    return Some(resolved);
                }
            }
        }
        if let Some(base_dir) = cfg.base_url_dir.as_deref()
            && let Some(norm) = normalize_workspace_join(base_dir, spec)
            && let Some(resolved) = resolve_js_candidate_path(index, &norm)
        {
            return Some(resolved);
        }
        None
    }

    /// Resolves the static directory prefix of a computed alias template import
    /// such as `` import(`@/plugins/${name}`) `` to a workspace-relative prefix
    /// ending in `/` (or `""` for workspace root).
    fn resolve_prefix(&self, from_file: &str, before_expr: &str) -> Option<String> {
        let cfg = self.config_for(from_file)?;
        let dir_part = before_expr.rsplit_once('/').map_or(before_expr, |(d, _)| d);
        let probe = if before_expr.contains('/') {
            format!("{dir_part}/")
        } else {
            before_expr.to_owned()
        };
        for rule in &cfg.paths {
            let Some(mid) = match_path_rule(rule, &probe) else {
                continue;
            };
            if rule.targets.len() != 1 {
                return None;
            }
            let expanded = if rule.suffix.is_some() {
                rule.targets[0].replacen('*', mid, 1)
            } else {
                rule.targets[0].clone()
            };
            let norm = expand_tsconfig_target(cfg, rule, &expanded)?;
            return Some(if norm.is_empty() {
                String::new()
            } else {
                format!("{norm}/")
            });
        }
        if let Some(base_dir) = cfg.base_url_dir.as_deref() {
            let norm = normalize_workspace_join(base_dir, dir_part)?;
            return Some(if norm.is_empty() {
                String::new()
            } else {
                format!("{norm}/")
            });
        }
        None
    }
}

fn match_path_rule<'a>(rule: &JsPathRule, spec: &'a str) -> Option<&'a str> {
    match &rule.suffix {
        None => (spec == rule.prefix).then_some(""),
        Some(sfx) => {
            if spec.len() >= rule.prefix.len() + sfx.len()
                && spec.starts_with(rule.prefix.as_str())
                && spec.ends_with(sfx.as_str())
            {
                Some(&spec[rule.prefix.len()..spec.len() - sfx.len()])
            } else {
                None
            }
        }
    }
}

fn expand_tsconfig_target(cfg: &JsTsConfig, rule: &JsPathRule, expanded: &str) -> Option<String> {
    let clean = expanded.replace('\\', "/");
    if let Some(rest) = clean.strip_prefix("${configDir}") {
        normalize_workspace_join(&cfg.leaf_dir, rest.trim_start_matches('/'))
    } else {
        let anchor = cfg.base_url_dir.as_deref().unwrap_or(&rule.origin_dir);
        normalize_workspace_join(anchor, &clean)
    }
}

fn normalize_workspace_join(base_dir: &str, rel: &str) -> Option<String> {
    let clean = rel.replace('\\', "/");
    if clean.starts_with('/')
        || clean.contains("://")
        || clean
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b == b':' && clean.as_bytes()[0].is_ascii_alphabetic())
    {
        return None;
    }
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in clean.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn strip_js_jsonc(raw: &str) -> String {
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

fn resolve_tsconfig_extends(
    workspace: &Workspace,
    from_file: &str,
    leaf_dir: &str,
    spec: &str,
) -> Option<String> {
    let clean = spec.replace('\\', "/");
    let candidate = if let Some(rest) = clean.strip_prefix("${configDir}") {
        normalize_workspace_join(leaf_dir, rest.trim_start_matches('/'))?
    } else if clean.starts_with('.') {
        normalize_workspace_join(file_dir(from_file), &clean)?
    } else {
        return None;
    };
    if candidate.is_empty() {
        return None;
    }
    let mut attempts = vec![candidate.clone()];
    if !candidate.ends_with(".json") {
        attempts.push(format!("{candidate}.json"));
        attempts.push(format!("{candidate}/tsconfig.json"));
    }
    attempts
        .into_iter()
        .find(|path| read_source(workspace, path).is_some())
}

fn load_js_ts_config(
    workspace: &Workspace,
    cfg_file: &str,
    leaf_dir: &str,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Option<JsTsConfig> {
    if depth > MAX_TSCONFIG_EXTENDS_DEPTH || !visited.insert(cfg_file.to_owned()) {
        return None;
    }
    let raw = read_source(workspace, cfg_file)?;
    let val: serde_json::Value = serde_json::from_str(&strip_js_jsonc(&raw)).ok()?;
    let cfg_dir = file_dir(cfg_file);
    let mut merged = JsTsConfig {
        base_url_dir: None,
        leaf_dir: leaf_dir.to_owned(),
        paths: Vec::new(),
    };
    let mut extends_specs = Vec::new();
    match val.get("extends") {
        Some(serde_json::Value::String(s)) => extends_specs.push(s.as_str()),
        Some(serde_json::Value::Array(arr)) => {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    extends_specs.push(s);
                }
            }
        }
        _ => {}
    }
    for ext in extends_specs {
        if let Some(parent_file) = resolve_tsconfig_extends(workspace, cfg_file, leaf_dir, ext)
            && let Some(parent_cfg) =
                load_js_ts_config(workspace, &parent_file, leaf_dir, depth + 1, visited)
        {
            if parent_cfg.base_url_dir.is_some() {
                merged.base_url_dir = parent_cfg.base_url_dir;
            }
            if !parent_cfg.paths.is_empty() {
                merged.paths = parent_cfg.paths;
            }
        }
    }
    if let Some(opts) = val.get("compilerOptions").and_then(|v| v.as_object()) {
        if let Some(raw_base) = opts.get("baseUrl").and_then(|v| v.as_str()) {
            let clean = raw_base.replace('\\', "/");
            let base_dir = if let Some(rest) = clean.strip_prefix("${configDir}") {
                normalize_workspace_join(leaf_dir, rest.trim_start_matches('/'))
            } else {
                normalize_workspace_join(cfg_dir, &clean)
            };
            if let Some(dir) = base_dir {
                merged.base_url_dir = Some(dir);
            }
        }
        if let Some(map) = opts.get("paths").and_then(|v| v.as_object()) {
            let mut rules = Vec::new();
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
                    if sfx.contains('*') {
                        continue;
                    }
                    rules.push(JsPathRule {
                        prefix: pfx.to_owned(),
                        suffix: Some(sfx.to_owned()),
                        targets,
                        origin_dir: cfg_dir.to_owned(),
                    });
                } else {
                    rules.push(JsPathRule {
                        prefix: pat.clone(),
                        suffix: None,
                        targets,
                        origin_dir: cfg_dir.to_owned(),
                    });
                }
            }
            // Exact matches first, then longest wildcard prefix/suffix first.
            rules.sort_by(|a, b| {
                a.suffix
                    .is_some()
                    .cmp(&b.suffix.is_some())
                    .then_with(|| b.prefix.len().cmp(&a.prefix.len()))
                    .then_with(|| {
                        b.suffix
                            .as_deref()
                            .map_or(0, str::len)
                            .cmp(&a.suffix.as_deref().map_or(0, str::len))
                    })
                    .then_with(|| a.prefix.cmp(&b.prefix))
            });
            merged.paths = rules;
        }
    }
    visited.remove(cfg_file);
    (merged.base_url_dir.is_some() || !merged.paths.is_empty()).then_some(merged)
}

/// Augments the index's static JS/TS `import` graph with barrel re-exports
/// (`export ... from`), CommonJS `require(...)`, dynamic `import(...)`, test
/// mocks (`vi.mock`/`jest.mock`), `tsconfig.json`/`jsconfig.json` path-alias
/// resolution, and conservative tracking of unresolved alias imports.
#[derive(Default)]
pub struct JsGraph {
    /// Files that re-export symbols from another file (barrel files).
    pub barrels: BTreeSet<String>,
    /// `target_file -> [re-exporting barrel edges]`.
    pub reexports: BTreeMap<String, Vec<ModuleEdge>>,
    /// `barrel_file -> [(line, non-relative specifier)]`.
    pub unresolved_reexports: BTreeMap<String, Vec<(usize, String)>>,
    /// `target_file -> [static dynamic import / require / mock edges]`.
    pub dynamic_imports: BTreeMap<String, Vec<ModuleEdge>>,
    /// Non-literal `import(expr)` / `require(expr)` sites that cannot be statically resolved.
    pub computed_dynamic: Vec<ComputedImport>,
    /// Unresolved non-relative path-alias imports (`@/...`, `~/...`, `#...`, `src/...`).
    pub alias_imports: Vec<(String, usize, String)>,
    /// Cached `file_path -> file-node definition ID` built once per graph so
    /// per-seed traversals avoid rescanning `index.definitions`.
    file_nodes: HashMap<String, usize>,
    /// Parsed `tsconfig.json`/`jsconfig.json` path-alias configurations.
    configs: JsConfigs,
    /// `target_file -> [static import edges resolved via tsconfig/jsconfig aliases]`.
    resolved_alias_imports: BTreeMap<String, Vec<ModuleEdge>>,
}

#[derive(Default)]
pub struct JsReach {
    /// `test_file -> (line, why, widen_whole_file)`.
    pub test_files: BTreeMap<String, (usize, String, bool)>,
    /// All non-test files reached via barrels or dynamic imports.
    pub reached_files: BTreeSet<String>,
    /// Barrel files touched (either changed directly or traversed on the way).
    pub touched_barrels: BTreeSet<String>,
    /// `(barrel, importer_file, line, specifier)` where a touched barrel may be
    /// imported via an unresolved path alias.
    pub alias_barrels: Vec<(String, String, usize, String)>,
    /// `(barrel, line, specifier)` for unresolved re-exports in a touched barrel.
    pub unresolved_barrels: Vec<(String, usize, String)>,
    /// `(importer_file, line, kind, target_file)` for computed dynamic imports
    /// that may load a changed or reached file.
    pub computed_hits: Vec<(String, usize, &'static str, String)>,
}

impl JsGraph {
    pub fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut graph = Self {
            file_nodes: index
                .definitions
                .iter()
                .enumerate()
                .filter(|(_, def)| def.kind == "file" && is_js_file(&def.location.file))
                .map(|(id, def)| (def.location.file.clone(), id))
                .collect(),
            configs: JsConfigs::build(workspace, index),
            ..Self::default()
        };
        for file in index.files.keys().filter(|f| is_js_file(f)) {
            if let Some(text) = read_source(workspace, file) {
                graph.scan_file(index, file, &text);
            }
        }
        graph
    }

    fn scan_file(&mut self, index: &Index, file: &str, text: &str) {
        const NON_REEXPORT_EXPORTS: &[&str] = &[
            "export default ",
            "export function ",
            "export async function ",
            "export class ",
            "export const ",
            "export let ",
            "export var ",
            "export interface ",
            "export enum ",
        ];
        let mut in_export_clause = false;
        let mut in_import_clause = false;
        let mut in_block_comment = false;
        for (offset, raw_line) in text.lines().enumerate() {
            let line_no = offset + 1;
            let trimmed = raw_line.trim();
            if in_block_comment {
                if let Some((_, rest)) = trimmed.split_once("*/") {
                    in_block_comment = false;
                    if rest.trim().is_empty() {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if trimmed.starts_with("/*") {
                if !trimmed.contains("*/") {
                    in_block_comment = true;
                }
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
            let code = strip_js_line_comment(raw_line);
            let code_trimmed = code.trim();

            // 1. Barrel re-exports: `export ... from '...'` (single-line or multi-line).
            if code_trimmed.starts_with("export ")
                && !NON_REEXPORT_EXPORTS
                    .iter()
                    .any(|kw| code_trimmed.starts_with(kw))
            {
                if let Some(spec) = extract_from_specifier(code_trimmed) {
                    self.record_reexport(index, file, line_no, &spec);
                    in_export_clause = false;
                } else if code_trimmed.contains('{') && !code_trimmed.contains('}') {
                    in_export_clause = true;
                }
            } else if in_export_clause {
                if let Some(spec) = extract_from_specifier(code_trimmed) {
                    self.record_reexport(index, file, line_no, &spec);
                    in_export_clause = false;
                } else if code_trimmed.contains('}') || code_trimmed.contains(';') {
                    in_export_clause = false;
                }
            }

            // 2. Static non-relative / path-alias imports (`import ... from '@/...'`,
            //    single-line, multi-line, or bare `import '@/...'`).
            if code_trimmed.starts_with("import ")
                || code_trimmed.starts_with("import{")
                || code_trimmed.starts_with("import'")
                || code_trimmed.starts_with("import\"")
            {
                if let Some(spec) = extract_from_specifier(code_trimmed)
                    .or_else(|| extract_bare_import_specifier(code_trimmed))
                {
                    self.record_static_import(index, file, line_no, &spec);
                    in_import_clause = false;
                } else if code_trimmed.contains('{') && !code_trimmed.contains('}') {
                    in_import_clause = true;
                }
            } else if in_import_clause {
                if let Some(spec) = extract_from_specifier(code_trimmed) {
                    self.record_static_import(index, file, line_no, &spec);
                    in_import_clause = false;
                } else if code_trimmed.contains('}') || code_trimmed.contains(';') {
                    in_import_clause = false;
                }
            }

            // 3. `import(...)`, `require(...)`, `require.resolve(...)`, `vi.mock(...)`,
            //    `jest.mock(...)`, `mock.module(...)`.
            self.scan_calls(index, file, line_no, code);
        }
    }

    fn record_static_import(&mut self, index: &Index, file: &str, line: usize, spec: &str) {
        if spec.starts_with('.') {
            return;
        }
        if let Some(target) = self.configs.resolve(index, file, spec) {
            if target != file {
                self.resolved_alias_imports
                    .entry(target)
                    .or_default()
                    .push(ModuleEdge {
                        from: file.to_owned(),
                        line,
                        kind: "import",
                    });
            }
        } else if is_alias_specifier(spec) || self.configs.matches_configured_path(file, spec) {
            self.alias_imports
                .push((file.to_owned(), line, spec.to_owned()));
        }
    }

    fn record_reexport(&mut self, index: &Index, file: &str, line: usize, spec: &str) {
        self.barrels.insert(file.to_owned());
        if spec.starts_with('.') {
            if let Some(target) = resolve_js_specifier(index, file, spec) {
                self.reexports.entry(target).or_default().push(ModuleEdge {
                    from: file.to_owned(),
                    line,
                    kind: "barrel re-export",
                });
            }
        } else if let Some(target) = self.configs.resolve(index, file, spec) {
            self.reexports.entry(target).or_default().push(ModuleEdge {
                from: file.to_owned(),
                line,
                kind: "barrel re-export",
            });
        } else {
            if is_alias_specifier(spec) || self.configs.matches_configured_path(file, spec) {
                self.alias_imports
                    .push((file.to_owned(), line, spec.to_owned()));
            }
            self.unresolved_reexports
                .entry(file.to_owned())
                .or_default()
                .push((line, spec.to_owned()));
        }
    }

    fn scan_calls(&mut self, index: &Index, file: &str, line: usize, code: &str) {
        let cjs_reexport = code.contains("module.exports")
            || code.contains("exports.")
            || code.contains("Object.assign(exports");
        for (needle, kind, check_computed) in [
            ("import(", "dynamic import", true),
            ("require(", "require", true),
            ("require.resolve(", "require", false),
            ("vi.mock(", "mock", false),
            ("jest.mock(", "mock", false),
            ("mock.module(", "mock", false),
        ] {
            for (at, _) in code.match_indices(needle) {
                if at > 0 {
                    let prev = code[..at].chars().next_back().unwrap_or(' ');
                    if prev.is_alphanumeric() || prev == '_' || prev == '$' || prev == '.' {
                        continue;
                    }
                }
                let rest = code[at + needle.len()..].trim_start();
                let arg = extract_first_call_arg(rest);
                let arg = arg.trim();
                if arg.is_empty() {
                    continue;
                }
                if let Some(spec) = unquote_static_js_string(arg) {
                    let resolved = if spec.starts_with('.') {
                        resolve_js_specifier(index, file, spec)
                    } else {
                        self.configs.resolve(index, file, spec)
                    };
                    if let Some(target) = resolved {
                        if cjs_reexport && kind == "require" {
                            self.barrels.insert(file.to_owned());
                            self.reexports.entry(target).or_default().push(ModuleEdge {
                                from: file.to_owned(),
                                line,
                                kind: "barrel re-export",
                            });
                        } else {
                            self.dynamic_imports
                                .entry(target)
                                .or_default()
                                .push(ModuleEdge {
                                    from: file.to_owned(),
                                    line,
                                    kind,
                                });
                        }
                    } else if !spec.starts_with('.')
                        && (is_alias_specifier(spec)
                            || self.configs.matches_configured_path(file, spec))
                    {
                        self.alias_imports
                            .push((file.to_owned(), line, spec.to_owned()));
                    }
                } else if check_computed {
                    // Computed expression or template string with `${...}`.
                    let prefix = if let Some(body) = arg.strip_prefix('`') {
                        let before_expr = body.split("${").next().unwrap_or("");
                        if before_expr.starts_with('.') {
                            template_static_prefix(file, arg)
                        } else if before_expr.is_empty() {
                            None
                        } else if is_alias_specifier(before_expr)
                            || self.configs.matches_configured_path(file, before_expr)
                        {
                            self.configs.resolve_prefix(file, before_expr)
                        } else {
                            // Ignore obviously non-relative, non-alias template strings like `` `node:${mod}` ``.
                            continue;
                        }
                    } else {
                        None
                    };
                    self.computed_dynamic.push(ComputedImport {
                        file: file.to_owned(),
                        line,
                        prefix,
                        kind,
                    });
                }
            }
        }
    }

    /// Checks whether any unresolved non-relative alias import (such as `@/billing`)
    /// could target `barrel_file`.
    pub fn barrel_alias_importer(&self, barrel_file: &str) -> Option<(String, usize, String)> {
        let dir = file_dir(barrel_file);
        let base = file_name(barrel_file);
        let stem = base.split('.').next().unwrap_or(base);
        let mut keys = Vec::new();
        if stem == "index" && !dir.is_empty() {
            keys.push(dir.to_owned());
            if let Some((_, tail)) = dir.split_once('/') {
                keys.push(tail.to_owned());
            }
            keys.push(file_name(dir).to_owned());
        } else if !stem.is_empty() {
            let no_ext = join_rel(dir, stem);
            if let Some((_, tail)) = no_ext.split_once('/') {
                keys.push(tail.to_owned());
            }
            keys.push(no_ext);
        }
        for (importer, line, spec) in &self.alias_imports {
            if importer == barrel_file {
                continue;
            }
            let normalized = spec
                .trim_start_matches("@/")
                .trim_start_matches("~/")
                .trim_start_matches('#')
                .trim_end_matches('/');
            if keys.iter().any(|key| {
                normalized == key
                    || ends_with_path_segment(normalized, key)
                    || ends_with_path_segment(key, normalized)
            }) {
                return Some((importer.clone(), *line, spec.clone()));
            }
        }
        None
    }

    fn incoming_static_imports<'a, 'b>(
        &self,
        index: &'a Index,
        current: &'b str,
    ) -> impl Iterator<Item = (&'a str, usize)> + use<'a, 'b> {
        self.file_nodes
            .get(current)
            .copied()
            .into_iter()
            .flat_map(move |node_id| index.incoming(node_id))
            .filter(move |edge| {
                edge.kind == Kind::Import
                    && edge.location.file != current
                    && is_js_file(&edge.location.file)
            })
            .map(|edge| (edge.location.file.as_str(), edge.location.start))
    }

    fn has_incoming_static_import(&self, index: &Index, current: &str, importer: &str) -> bool {
        self.incoming_static_imports(index, current)
            .any(|(from, _)| from == importer)
    }

    /// Transitively follows barrel re-exports, static `require`/`import()`/mock
    /// edges, `tsconfig.json`/`jsconfig.json` path-alias imports, and static
    /// `index` file imports starting from `starts`.
    pub fn reach_from<'a>(&'a self, index: &'a Index, starts: &'a [String]) -> JsReach {
        let mut reach = JsReach::default();
        // Queue entries: (file, via_barrel_or_dynamic, why_chain).
        let mut visited = HashSet::<&'a str>::with_capacity(starts.len().max(8));
        let mut queue = VecDeque::<(&'a str, bool, String)>::new();
        for start in starts {
            if visited.insert(start.as_str()) {
                let is_barrel = self.barrels.contains(start);
                if is_barrel {
                    reach.touched_barrels.insert(start.clone());
                }
                queue.push_back((start.as_str(), is_barrel, String::new()));
            }
        }

        while let Some((current, widened, prefix_why)) = queue.pop_front() {
            for computed in &self.computed_dynamic {
                if computed.file != current && computed.matches(current, "") {
                    reach.computed_hits.push((
                        computed.file.clone(),
                        computed.line,
                        computed.kind,
                        current.to_owned(),
                    ));
                }
            }
            let mut step = |from: &'a str, line: usize, kind: &str| {
                let why = join_why(&prefix_why, &format!("{kind} at {from}:{line} → {current}"));
                if is_any_test_file(from) {
                    reach
                        .test_files
                        .entry(from.to_owned())
                        .or_insert((line, why, true));
                } else if visited.insert(from) {
                    reach.reached_files.insert(from.to_owned());
                    queue.push_back((from, true, why));
                }
            };
            // 1. Barrel re-exports of `current`.
            for edge in self.reexports.get(current).into_iter().flatten() {
                reach.touched_barrels.insert(edge.from.clone());
                step(&edge.from, edge.line, edge.kind);
            }
            // 2. Static `import('./...')`, `require('./...')`, `vi.mock('./...')`.
            for edge in self.dynamic_imports.get(current).into_iter().flatten() {
                step(&edge.from, edge.line, edge.kind);
            }
            // 3. Static `import` edges already indexed in `index` (needed once
            //    we have stepped through a barrel or dynamic import!), plus
            //    configured `tsconfig.json`/`jsconfig.json` path-alias imports
            //    (following unindexed ones such as `extends` targets directly too).
            if widened {
                for (importer, line) in self.incoming_static_imports(index, current) {
                    step(importer, line, "import");
                }
                for edge in self
                    .resolved_alias_imports
                    .get(current)
                    .into_iter()
                    .flatten()
                {
                    step(&edge.from, edge.line, edge.kind);
                }
            } else {
                for edge in self
                    .resolved_alias_imports
                    .get(current)
                    .into_iter()
                    .flatten()
                {
                    if !self.has_incoming_static_import(index, current, &edge.from) {
                        step(&edge.from, edge.line, edge.kind);
                    }
                }
            }
        }

        for barrel in &reach.touched_barrels {
            if let Some((importer, line, spec)) = self.barrel_alias_importer(barrel) {
                reach
                    .alias_barrels
                    .push((barrel.clone(), importer, line, spec));
            }
            if let Some(list) = self.unresolved_reexports.get(barrel) {
                for (line, spec) in list {
                    reach
                        .unresolved_barrels
                        .push((barrel.clone(), *line, spec.clone()));
                }
            }
        }
        reach
    }

    /// Follows direct & transitive static `import` / re-export / dynamic-import
    /// edges to discover Deno test files (`*_test.ts`, `*.test.ts`, `test.ts`),
    /// including namespace (`import * as mod`) and side-effect imports.
    pub fn reach_deno_tests<'a>(
        &'a self,
        index: &'a Index,
        starts: &'a [String],
    ) -> BTreeMap<String, (usize, String)> {
        let mut test_files = BTreeMap::<String, (usize, String)>::new();
        let mut visited = HashSet::<&'a str>::with_capacity(starts.len().max(8));
        let mut queue = VecDeque::<(&'a str, String)>::new();
        for start in starts {
            if visited.insert(start.as_str()) {
                queue.push_back((start.as_str(), String::new()));
            }
        }
        while let Some((current, prefix_why)) = queue.pop_front() {
            let mut step = |from: &'a str, line: usize, kind: &str| {
                let why = join_why(&prefix_why, &format!("{kind} at {from}:{line} → {current}"));
                if is_deno_test_file(from) {
                    test_files.entry(from.to_owned()).or_insert((line, why));
                } else if visited.insert(from) {
                    queue.push_back((from, why));
                }
            };
            for (importer, line) in self.incoming_static_imports(index, current) {
                step(importer, line, "import");
            }
            for edge in self
                .reexports
                .get(current)
                .into_iter()
                .chain(self.dynamic_imports.get(current))
                .chain(self.resolved_alias_imports.get(current))
                .flatten()
            {
                step(&edge.from, edge.line, edge.kind);
            }
        }
        test_files
    }
}

fn ends_with_path_segment(haystack: &str, needle: &str) -> bool {
    haystack.len() > needle.len()
        && haystack.ends_with(needle)
        && haystack.as_bytes()[haystack.len() - needle.len() - 1] == b'/'
}

fn join_why(prefix: &str, next: &str) -> String {
    if prefix.is_empty() {
        next.to_owned()
    } else {
        format!("{next} · {prefix}")
    }
}

fn strip_js_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(_), b'\\') => i += 1,
            (Some(q), b) if b == q => quote = None,
            (None, b'"' | b'\'' | b'`') => quote = Some(bytes[i]),
            (None, b'/') if bytes.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn extract_from_specifier(line: &str) -> Option<String> {
    let idx = line.rfind("from")?;
    let before = line[..idx].chars().next_back();
    if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$') {
        return None;
    }
    let after = &line[idx + 4..];
    if !after.starts_with(|c: char| c.is_whitespace() || c == '\'' || c == '"') {
        return None;
    }
    let after = after.trim_start();
    let quote = after.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &after[1..];
    let end = rest.find(quote)?;
    let spec = &rest[..end];
    (!spec.is_empty()).then(|| spec.to_owned())
}

fn extract_bare_import_specifier(line: &str) -> Option<String> {
    let after = line.strip_prefix("import")?.trim_start();
    let quote = after.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &after[1..];
    let end = rest.find(quote)?;
    let spec = &rest[..end];
    (!spec.is_empty()).then(|| spec.to_owned())
}

fn extract_first_call_arg(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(_), b'\\') => i += 1,
            (Some(q), b) if b == q => quote = None,
            (None, b'"' | b'\'' | b'`') => quote = Some(bytes[i]),
            (None, b'(' | b'[' | b'{') => depth += 1,
            (None, b')' | b']' | b'}') => {
                if depth == 0 {
                    return &rest[..i];
                }
                depth -= 1;
            }
            (None, b',') if depth == 0 => return &rest[..i],
            _ => {}
        }
        i += 1;
    }
    rest
}

fn unquote_static_js_string(arg: &str) -> Option<&str> {
    for q in ['"', '\''] {
        if let Some(body) = arg.strip_prefix(q).and_then(|s| s.strip_suffix(q))
            && !body.contains(q)
        {
            return Some(body);
        }
    }
    if let Some(body) = arg.strip_prefix('`').and_then(|s| s.strip_suffix('`'))
        && !body.contains("${")
        && !body.contains('`')
    {
        return Some(body);
    }
    None
}

fn is_alias_specifier(spec: &str) -> bool {
    spec.starts_with("@/")
        || spec.starts_with("~/")
        || spec.starts_with('#')
        || spec.starts_with("src/")
        || (spec.starts_with('$') && spec.contains('/'))
}

fn template_static_prefix(from_file: &str, arg: &str) -> Option<String> {
    let body = arg.strip_prefix('`')?;
    let before_expr = body.split("${").next()?;
    if !before_expr.starts_with('.') {
        return None;
    }
    let dir_part = before_expr.rsplit_once('/').map_or(before_expr, |(d, _)| d);
    let resolved = resolve_relative_path(from_file, dir_part)?;
    Some(if resolved.is_empty() {
        String::new()
    } else {
        format!("{resolved}/")
    })
}

pub fn resolve_relative_path(from: &str, literal: &str) -> Option<String> {
    if literal.is_empty() || literal.starts_with('/') || literal.contains("://") {
        return None;
    }
    let mut parts: Vec<&str> = match from.rsplit_once('/') {
        Some((directory, _)) => directory.split('/').collect(),
        None => Vec::new(),
    };
    for part in literal.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn resolve_js_candidate_path(index: &Index, base: &str) -> Option<String> {
    if !base.is_empty() && index.files.contains_key(base) {
        return Some(base.to_owned());
    }
    let extensions = ["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];
    if base.is_empty() {
        for ext in extensions {
            let candidate = format!("index.{ext}");
            if index.files.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        return None;
    }
    let path = Path::new(base);
    let ext = path.extension().and_then(|e| e.to_str());
    let is_js_ext = matches!(
        ext,
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    );
    for candidate_ext in extensions {
        if !is_js_ext {
            let file = format!("{base}.{candidate_ext}");
            if index.files.contains_key(&file) {
                return Some(file);
            }
            let barrel = format!("{base}/index.{candidate_ext}");
            if index.files.contains_key(&barrel) {
                return Some(barrel);
            }
        } else if matches!(ext, Some("js" | "jsx" | "mjs" | "cjs"))
            && let Some(replaced) = path.with_extension(candidate_ext).to_str()
            && index.files.contains_key(replaced)
        {
            return Some(replaced.to_owned());
        }
    }
    None
}

fn resolve_js_specifier(index: &Index, from: &str, spec: &str) -> Option<String> {
    let base = resolve_relative_path(from, spec)?;
    resolve_js_candidate_path(index, &base)
}

/// Checks if a runner configuration file (`jest.config.*`, `vitest.config.*`,
/// `vite.config.*`, `playwright.config.*`, `bunfig.toml`, or `deno.json`/`deno.jsonc`
/// preload/importMap entries) under `runner_root` references `changed_file` (e.g.
/// via `setupFiles`, `setupFilesAfterEnv`, `preload`, `importMap`, or `globalSetup`).
pub fn config_reference(
    workspace: &Workspace,
    index: &Index,
    runner_root: &str,
    changed_file: &str,
) -> Option<String> {
    if is_shared_js_config_or_setup(changed_file) {
        return None;
    }
    let changed_base = file_name(changed_file);
    let changed_stem = changed_base.split('.').next().unwrap_or(changed_base);
    for config in index.files.keys() {
        if !under(config, runner_root) || config == changed_file {
            continue;
        }
        let name = file_name(config);
        let is_deno_config = matches!(name, "deno.json" | "deno.jsonc");
        let is_config = is_deno_config
            || JS_CONFIG_PREFIXES.iter().any(|p| name.starts_with(p))
            || name == "bunfig.toml";
        if !is_config {
            continue;
        }
        let Some(text) = read_source(workspace, config) else {
            continue;
        };
        if !text.contains(changed_stem) {
            continue;
        }
        let mut in_deno_preload = false;
        for line in text.lines() {
            // In deno.json / deno.jsonc, ignore normal library `exports` entries
            // and inspect only setup/import-map/preload references (including
            // multi-line `"preload": [ ... ]` arrays).
            if is_deno_config {
                let is_preload_key = line.contains("\"preload\"") || line.contains("'preload'");
                if is_preload_key && line.contains('[') && !line.contains(']') {
                    in_deno_preload = true;
                }
                let inspect = in_deno_preload
                    || is_preload_key
                    || line.contains("importMap")
                    || line.contains("preload")
                    || line.contains("setup");
                if in_deno_preload && line.contains(']') {
                    in_deno_preload = false;
                }
                if !inspect {
                    continue;
                }
            }
            for quote in ['"', '\''] {
                let mut parts = line.split(quote);
                parts.next();
                while let Some(lit) = parts.next() {
                    if lit.contains(changed_stem)
                        && (lit == changed_file
                            || lit.trim_start_matches("./") == changed_file
                            || resolve_js_specifier(index, config, lit).as_deref()
                                == Some(changed_file)
                            || resolve_relative_path(config, lit).as_deref() == Some(changed_file)
                            || ends_with_path_segment(lit, changed_base))
                    {
                        return Some(config.clone());
                    }
                    parts.next();
                }
            }
        }
    }
    None
}

/// Shared transitive reach result for file-level module graphs (Dart and Ruby).
#[derive(Default)]
pub struct ModuleReach {
    /// `test_file -> (line, why)`.
    pub test_files: BTreeMap<String, (usize, String)>,
    /// Non-test files reached transitively.
    pub reached_files: BTreeSet<String>,
}

fn walk_module_edges(
    edges_map: &BTreeMap<String, Vec<ModuleEdge>>,
    starts: &[String],
    is_test: impl Fn(&str) -> bool,
) -> ModuleReach {
    let mut reach = ModuleReach::default();
    let mut visited = HashSet::<&str>::with_capacity(starts.len().max(8));
    let mut queue = VecDeque::<(&str, String)>::new();
    for start in starts {
        if visited.insert(start.as_str()) {
            queue.push_back((start.as_str(), String::new()));
        }
    }
    while let Some((current, prefix_why)) = queue.pop_front() {
        for edge in edges_map.get(current).into_iter().flatten() {
            let why = join_why(
                &prefix_why,
                &format!("{} at {}:{} → {current}", edge.kind, edge.from, edge.line),
            );
            if is_test(&edge.from) {
                reach
                    .test_files
                    .entry(edge.from.clone())
                    .or_insert((edge.line, why));
            } else if visited.insert(edge.from.as_str()) {
                reach.reached_files.insert(edge.from.clone());
                queue.push_back((edge.from.as_str(), why));
            }
        }
    }
    reach
}

/// Dart / Flutter `import`, `export`, and `part` dependency graph.
#[derive(Default)]
pub struct DartGraph {
    /// `target_dart_file -> [importing / exporting / part edges]`.
    pub imports: BTreeMap<String, Vec<ModuleEdge>>,
    /// Files importing `dart:mirrors` (runtime reflection).
    pub reflection_sites: Vec<(String, usize)>,
}

impl DartGraph {
    pub fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut graph = Self::default();
        // Discover local Dart package names from `pubspec.yaml` -> `<dir>/lib`.
        let mut packages = HashMap::<String, String>::new();
        for file in index
            .files
            .keys()
            .filter(|f| *f == "pubspec.yaml" || f.ends_with("/pubspec.yaml"))
        {
            if let Some(text) = read_source(workspace, file)
                && let Some(pkg_name) = parse_pubspec_name(&text)
            {
                packages.insert(pkg_name, join_rel(file_dir(file), "lib"));
            }
        }
        for file in index.files.keys().filter(|f| f.ends_with(".dart")) {
            if let Some(text) = read_source(workspace, file) {
                graph.scan_file(index, &packages, file, &text);
            }
        }
        graph
    }

    fn scan_file(
        &mut self,
        index: &Index,
        packages: &HashMap<String, String>,
        file: &str,
        text: &str,
    ) {
        let mut in_block_comment = false;
        let mut pending: Option<(&'static str, usize, String)> = None;

        for (offset, raw_line) in text.lines().enumerate() {
            let line_no = offset + 1;
            let mut active = raw_line;
            if in_block_comment {
                if let Some((_, rest)) = active.split_once("*/") {
                    in_block_comment = false;
                    active = rest;
                } else {
                    continue;
                }
            }
            let mut trimmed = active.trim();
            while let Some(after_open) = trimmed.strip_prefix("/*") {
                if let Some((_, rest)) = after_open.split_once("*/") {
                    trimmed = rest.trim();
                } else {
                    in_block_comment = true;
                    trimmed = "";
                    break;
                }
            }
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            let code = strip_js_line_comment(trimmed).trim();
            if code.is_empty() {
                continue;
            }
            if let Some((kind, start_line, mut buf)) = pending.take() {
                buf.push(' ');
                buf.push_str(code);
                if code.contains(';') {
                    self.record_directive(index, packages, file, start_line, kind, &buf);
                } else {
                    pending = Some((kind, start_line, buf));
                }
                continue;
            }
            let directive_kind = if code.starts_with("part of ") {
                Some("part of")
            } else {
                ["import", "export", "part"].into_iter().find(|&kw| {
                    code.strip_prefix(kw)
                        .is_some_and(|rest| rest.starts_with([' ', '\'', '"']))
                })
            };
            if let Some(kind) = directive_kind {
                if code.contains(';') {
                    self.record_directive(index, packages, file, line_no, kind, code);
                } else {
                    pending = Some((kind, line_no, code.to_owned()));
                }
            }
        }
    }

    fn record_directive(
        &mut self,
        index: &Index,
        packages: &HashMap<String, String>,
        file: &str,
        line: usize,
        kind: &'static str,
        directive: &str,
    ) {
        for uri in extract_quoted_literals(directive) {
            if uri == "dart:mirrors" {
                self.reflection_sites.push((file.to_owned(), line));
                continue;
            }
            if uri.starts_with("dart:") || !uri.ends_with(".dart") {
                continue;
            }
            let Some(target) = resolve_dart_uri(index, packages, file, uri) else {
                continue;
            };
            if target == file {
                continue;
            }
            // A library and its `part` share one compilation unit: edits to
            // either side affect importers of the other.
            if matches!(kind, "part" | "part of") {
                self.imports
                    .entry(file.to_owned())
                    .or_default()
                    .push(ModuleEdge {
                        from: target.clone(),
                        line,
                        kind,
                    });
            }
            self.imports.entry(target).or_default().push(ModuleEdge {
                from: file.to_owned(),
                line,
                kind,
            });
        }
    }

    pub fn reach_from(&self, starts: &[String]) -> ModuleReach {
        walk_module_edges(&self.imports, starts, is_dart_test_path)
    }
}

fn parse_pubspec_name(text: &str) -> Option<String> {
    for raw in text.lines() {
        // Top-level YAML key (no leading indentation).
        if raw.starts_with([' ', '\t', '#']) {
            continue;
        }
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if let Some(rest) = line.strip_prefix("name:") {
            let pkg = rest.trim().trim_matches(['"', '\'']);
            if !pkg.is_empty() {
                return Some(pkg.to_owned());
            }
        }
    }
    None
}

fn extract_quoted_literals(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == b {
                    if j > start {
                        out.push(&text[start..j]);
                    }
                    i = j;
                    break;
                }
                j += 1;
            }
        }
        i += 1;
    }
    out
}

fn resolve_dart_uri(
    index: &Index,
    packages: &HashMap<String, String>,
    from: &str,
    uri: &str,
) -> Option<String> {
    if let Some(rest) = uri.strip_prefix("package:") {
        let (pkg, rel) = rest.split_once('/')?;
        let lib_dir = packages.get(pkg)?;
        let candidate = format!("{lib_dir}/{rel}");
        return index.files.contains_key(&candidate).then_some(candidate);
    }
    let resolved = resolve_relative_path(from, uri)?;
    index.files.contains_key(&resolved).then_some(resolved)
}

/// Maps a changed Dart source file (`lib/<path>.dart` or `lib/src/<path>.dart`)
/// to any existing matching convention test files (`test/<path>_test.dart`).
pub fn dart_convention_tests(index: &Index, root: &str, file: &str) -> Vec<String> {
    let Some(relative) = strip_root(root, file) else {
        return Vec::new();
    };
    let Some(lib_rel) = relative
        .strip_prefix("lib/")
        .and_then(|s| s.strip_suffix(".dart"))
    else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for stem in std::iter::once(lib_rel).chain(lib_rel.strip_prefix("src/")) {
        let candidate = join_rel(root, &format!("test/{stem}_test.dart"));
        if index.files.contains_key(&candidate) && !matches.contains(&candidate) {
            matches.push(candidate);
        }
    }
    matches
}

/// Maps a changed JS/TS source file (`<path>.ts`/`.tsx`/`.js`/...) to any
/// existing matching Deno convention test files (`<path>_test.<ext>`,
/// `<path>.test.<ext>`, plus mirrored `tests/` and `test/` locations).
pub fn deno_convention_tests(index: &Index, root: &str, file: &str) -> Vec<String> {
    if is_deno_test_file(file) {
        return Vec::new();
    }
    let Some(relative) = strip_root(root, file) else {
        return Vec::new();
    };
    let exts = ["ts", "tsx", "mts", "js", "mjs", "jsx", "cjs", "cts"];
    let Some((stem_path, ext)) = exts.iter().find_map(|ext| {
        relative
            .strip_suffix(&format!(".{ext}"))
            .map(|stem| (stem, *ext))
    }) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    let mut try_stem = |base_stem: &str| {
        for cand_ext in std::iter::once(ext).chain(["ts", "tsx", "js", "jsx", "mts", "mjs"]) {
            for suffix in ["_test", ".test"] {
                let candidate = join_rel(root, &format!("{base_stem}{suffix}.{cand_ext}"));
                if index.files.contains_key(&candidate) && !matches.contains(&candidate) {
                    matches.push(candidate);
                }
            }
        }
    };
    try_stem(stem_path);
    for src_prefix in ["src/", "lib/"] {
        if let Some(inner) = stem_path.strip_prefix(src_prefix) {
            try_stem(&format!("tests/{inner}"));
            try_stem(&format!("test/{inner}"));
        }
    }
    matches
}

/// Ruby `require_relative`/`require` graph and dynamic-loader detector.
#[derive(Default)]
pub struct RubyGraph {
    /// `target_rb_file -> [requiring rb edges]`.
    pub requires: BTreeMap<String, Vec<ModuleEdge>>,
    /// Dynamic Ruby loaders (`Dir.glob` + `require`, `Zeitwerk`, `autoload`, `require(expr)`).
    pub dynamic_loaders: Vec<(String, usize, &'static str)>,
}

impl RubyGraph {
    pub fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut graph = Self::default();
        let rb_files: Vec<String> = index
            .files
            .keys()
            .filter(|file| file.ends_with(".rb"))
            .cloned()
            .collect();
        for file in &rb_files {
            let Some(text) = read_source(workspace, file) else {
                continue;
            };
            for (offset, raw_line) in text.lines().enumerate() {
                let line_no = offset + 1;
                let trimmed = raw_line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if trimmed.contains("Zeitwerk") {
                    graph
                        .dynamic_loaders
                        .push((file.clone(), line_no, "Zeitwerk autoloader"));
                } else if trimmed.starts_with("autoload ") || trimmed.starts_with("autoload(") {
                    graph
                        .dynamic_loaders
                        .push((file.clone(), line_no, "Ruby autoload"));
                } else if (trimmed.contains("Dir.glob") || trimmed.contains("Dir["))
                    && trimmed.contains("require")
                {
                    graph
                        .dynamic_loaders
                        .push((file.clone(), line_no, "dynamic Dir glob require"));
                }
                let req = strip_ruby_keyword(trimmed, "require_relative")
                    .map(|rest| (rest, "require_relative", "dynamic require_relative", true))
                    .or_else(|| {
                        strip_ruby_keyword(trimmed, "require")
                            .map(|rest| (rest, "require", "dynamic require", false))
                    });
                if let Some((rest, kind, dyn_kind, is_relative)) = req {
                    if let Some(lit) = extract_ruby_string(rest) {
                        let resolved = if is_relative {
                            resolve_ruby_relative(index, file, lit)
                        } else {
                            resolve_ruby_require(index, &rb_files, lit)
                        };
                        if let Some(target) = resolved {
                            graph.requires.entry(target).or_default().push(ModuleEdge {
                                from: file.clone(),
                                line: line_no,
                                kind,
                            });
                        }
                    } else if !rest.is_empty() && (is_relative || !rest.starts_with('=')) {
                        graph
                            .dynamic_loaders
                            .push((file.clone(), line_no, dyn_kind));
                    }
                }
            }
        }
        graph
    }

    pub fn reach_from(&self, starts: &[String]) -> ModuleReach {
        walk_module_edges(&self.requires, starts, |file| {
            file.ends_with("_spec.rb") || is_test_file(file)
        })
    }
}

fn strip_ruby_keyword<'a>(trimmed: &'a str, kw: &str) -> Option<&'a str> {
    let rest = trimmed.strip_prefix(kw)?;
    if rest.starts_with(char::is_whitespace) || rest.starts_with('(') {
        Some(rest.trim_start().trim_start_matches('(').trim_start())
    } else {
        None
    }
}

fn extract_ruby_string(rest: &str) -> Option<&str> {
    for q in ['\'', '"'] {
        if let Some(after) = rest.strip_prefix(q)
            && let Some(end) = after.find(q)
        {
            let body = &after[..end];
            if !(body.is_empty() || (q == '"' && body.contains("#{"))) {
                return Some(body);
            }
        }
    }
    None
}

fn resolve_ruby_relative(index: &Index, from: &str, lit: &str) -> Option<String> {
    let base = resolve_relative_path(from, lit)?;
    if index.files.contains_key(&base) {
        return Some(base);
    }
    let with_rb = format!("{base}.rb");
    index.files.contains_key(&with_rb).then_some(with_rb)
}

fn resolve_ruby_require(index: &Index, rb_files: &[String], lit: &str) -> Option<String> {
    let normalized = lit.strip_suffix(".rb").unwrap_or(lit);
    let direct = format!("{normalized}.rb");
    if index.files.contains_key(&direct) {
        return Some(direct);
    }
    let in_lib = format!("lib/{normalized}.rb");
    if index.files.contains_key(&in_lib) {
        return Some(in_lib);
    }
    let suffix = format!("/{normalized}.rb");
    let mut matches = rb_files.iter().filter(|file| file.ends_with(&suffix));
    let first = matches.next()?;
    matches.next().is_none().then(|| first.clone())
}

/// Leverages Wave 1's indexed Ruby RSpec `describe`/`context`/`it`/`specify`
/// test blocks: matches changed/reached Ruby classes, modules, and methods
/// against `RSpec.describe MyApp::OrderService` and nested `describe '#total'`
/// blocks even when examples call `described_class` without repeating the class
/// name.
pub fn rspec_subject_tests(index: &Index, ids: &[usize]) -> Vec<(usize, usize, bool)> {
    // Collect target (full_subject, short_subject, optional_method_name) from Ruby definitions.
    let mut subjects = HashSet::<&str>::new();
    let mut short_subjects = HashSet::<&str>::new();
    let mut methods_by_subject = HashMap::<&str, HashSet<&str>>::new();
    for &id in ids {
        let def = &index.definitions[id];
        if !def.location.file.ends_with(".rb")
            || def.test
            || matches!(def.kind.as_str(), "file" | "module" if def.kind == "file")
        {
            continue;
        }
        let rel_name = name(def);
        if matches!(def.kind.as_str(), "class" | "module") {
            subjects.insert(rel_name);
            short_subjects.insert(short_name(rel_name));
        } else if let Some((owner, method)) = rel_name.rsplit_once("::") {
            subjects.insert(owner);
            short_subjects.insert(short_name(owner));
            methods_by_subject.entry(owner).or_default().insert(method);
            methods_by_subject
                .entry(short_name(owner))
                .or_default()
                .insert(method);
        }
    }
    if subjects.is_empty() {
        return Vec::new();
    }
    // Check which short class names are unambiguous across indexed Ruby classes/modules.
    let mut short_counts = HashMap::<&str, usize>::new();
    for def in &index.definitions {
        if def.location.file.ends_with(".rb") && matches!(def.kind.as_str(), "class" | "module") {
            *short_counts.entry(short_name(name(def))).or_default() += 1;
        }
    }
    let unique_shorts: HashSet<&str> = short_subjects
        .into_iter()
        .filter(|short| short_counts.get(short).copied().unwrap_or(0) == 1)
        .collect();

    // Group indexed RSpec test blocks by their top-level unquoted subject.
    let mut top_matches = BTreeMap::<&str, Vec<(usize, Vec<String>)>>::new();
    for (id, def) in index.definitions.iter().enumerate() {
        if !def.test || !def.location.file.ends_with(".rb") {
            continue;
        }
        let segments: Vec<String> = split_rspec_segments(name(def));
        let Some(first) = segments.first() else {
            continue;
        };
        let matched = subjects.contains(first.as_str()) || unique_shorts.contains(first.as_str());
        if matched {
            top_matches
                .entry(def.location.file.as_str())
                .or_default()
                .push((id, segments));
        }
    }

    let mut hits = Vec::new();
    for (_file, blocks) in top_matches {
        // Prefer nested `describe '#method'` / `describe '.method'` blocks when
        // a specific method changed and has matching nested RSpec blocks;
        // otherwise select the top-level `RSpec.describe` block.
        let mut method_specific = Vec::new();
        for &(id, ref segments) in &blocks {
            if segments.len() >= 2
                && let Some(first) = segments.first()
                && let Some(methods) = methods_by_subject.get(first.as_str())
                && segments[1..].iter().any(|seg| {
                    let clean = seg.trim_start_matches(['#', '.']);
                    methods.contains(clean)
                })
            {
                method_specific.push(id);
            }
        }
        if !method_specific.is_empty() {
            for id in method_specific {
                hits.push((id, 1, true));
            }
        } else if let Some((top_id, _)) = blocks.iter().min_by_key(|(_, segs)| segs.len()) {
            hits.push((*top_id, 1, true));
        }
    }
    hits
}

/// Splits an indexed RSpec test path like `"\"MyApp::OrderService\"::\"#total\""`
/// into unquoted segments `["MyApp::OrderService", "#total"]`.
fn split_rspec_segments(path: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut rest = path;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix('"')
            && let Some(close) = after_open.find('"')
        {
            segments.push(after_open[..close].to_owned());
            rest = &after_open[close + 1..];
            rest = rest.strip_prefix("::").unwrap_or(rest);
            continue;
        }
        match rest.split_once("::") {
            Some((head, tail)) => {
                segments.push(head.trim_matches('"').to_owned());
                rest = tail;
            }
            None => {
                segments.push(rest.trim_matches('"').to_owned());
                break;
            }
        }
    }
    segments
}

/// The languages whose test runners `test --affected` reaches through the
/// names one file declares and another can see: Java and Kotlin, C#, PHP,
/// Elixir and Swift.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    Jvm,
    Dotnet,
    Php,
    Elixir,
    Swift,
}

impl Family {
    /// The family of a source file. A Swift package manifest is build
    /// configuration, and so are Gradle's Kotlin scripts (`.kts`).
    pub fn of(file: &str) -> Option<Self> {
        let name = file_name(file);
        if name == "Package.swift" || name.starts_with("Package@swift") {
            return None;
        }
        match name.rsplit_once('.')?.1 {
            "java" | "kt" => Some(Self::Jvm),
            "cs" => Some(Self::Dotnet),
            "php" => Some(Self::Php),
            "ex" | "exs" => Some(Self::Elixir),
            "swift" => Some(Self::Swift),
            _ => None,
        }
    }
}

/// Whether `file` holds tests or their support code by its language's
/// conventions: a test file name, a `test`/`tests` directory, Maven and Gradle
/// `src/test`, a .NET test project such as `App.Tests`, or SwiftPM `Tests`.
pub fn is_polyglot_test_file(file: &str) -> bool {
    let Some(family) = Family::of(file) else {
        return false;
    };
    is_test_file(file)
        || match family {
            Family::Jvm => has_dir_segment(file, "src/test/"),
            Family::Dotnet => file
                .split('/')
                .rev()
                .skip(1)
                .any(|dir| dir.ends_with("Tests") || dir.ends_with("Test")),
            Family::Swift => has_dir_segment(file, "Tests/"),
            Family::Php | Family::Elixir => false,
        }
}

/// Framework markers that load a class by reflection or convention rather
/// than through a name another file writes, such as a Spring `@Service` or an
/// ASP.NET controller. Tests reach such code without naming it.
const FRAMEWORK_MARKERS: &[(Family, &str)] = &[
    (Family::Jvm, "@Component"),
    (Family::Jvm, "@Service"),
    (Family::Jvm, "@Repository"),
    (Family::Jvm, "@Controller"),
    (Family::Jvm, "@RestController"),
    (Family::Jvm, "@ControllerAdvice"),
    (Family::Jvm, "@RestControllerAdvice"),
    (Family::Jvm, "@Configuration"),
    (Family::Jvm, "@SpringBootApplication"),
    (Family::Jvm, "@Named"),
    (Family::Jvm, "@ApplicationScoped"),
    (Family::Jvm, "@RequestScoped"),
    (Family::Jvm, "@Singleton"),
    (Family::Jvm, "@Path"),
    (Family::Jvm, "@WebServlet"),
    (Family::Jvm, "JpaRepository<"),
    (Family::Jvm, "CrudRepository<"),
    (Family::Dotnet, "[ApiController"),
    (Family::Dotnet, ": ControllerBase"),
    (Family::Dotnet, ": Controller"),
    (Family::Dotnet, "IRequestHandler<"),
    (Family::Dotnet, "INotificationHandler<"),
    (Family::Dotnet, ": Hub"),
    (Family::Dotnet, ": BackgroundService"),
    (Family::Dotnet, "IHostedService"),
    (Family::Dotnet, ": Profile"),
    (Family::Dotnet, "AbstractValidator<"),
    (Family::Php, "extends Controller"),
    (Family::Php, "extends AbstractController"),
    (Family::Php, "#[Route"),
    (Family::Php, "@Route("),
    (Family::Php, "Route::"),
    (Family::Php, "extends ServiceProvider"),
    (Family::Php, "implements EventSubscriberInterface"),
    (Family::Php, "extends Command"),
    (Family::Php, "#[AsCommand"),
    (Family::Php, "#[AsEventListener"),
    (Family::Php, "#[AsMessageHandler"),
    (Family::Elixir, "use Application"),
    (Family::Elixir, "Phoenix.Router"),
    (Family::Elixir, "Phoenix.Endpoint"),
    (Family::Elixir, ", :router"),
];

/// What one C#, Java, Kotlin, PHP, Elixir or Swift file declares and names.
#[derive(Default)]
struct SourceFacts {
    /// The package, namespaces or SwiftPM target the file declares into.
    scopes: Vec<String>,
    /// Scopes whose names the file sees unqualified: imports with `*`,
    /// `using` namespaces, Swift modules it imports.
    visible: Vec<String>,
    /// Identifier tokens, with the first line each appears on.
    tokens: HashMap<String, usize>,
    /// Each name written with a qualifier, such as `Tax` in `com.acme.Tax`
    /// or `Acme\Money`: the qualifiers it appears with.
    qualified: HashMap<String, Vec<String>>,
    /// Names the text declares that the index may not record: Java records,
    /// enums and annotations, C# extension methods, PHP enums, the protocol
    /// and types an Elixir `defimpl` implements for.
    declared: Vec<String>,
    /// C# `global using` namespaces, which every file in the project sees.
    global_usings: Vec<String>,
    /// Elixir aliases: `alias Acme.Billing` makes `Billing` stand for it.
    aliases: HashMap<String, String>,
    /// A framework marker and its line.
    dynamic: Option<(usize, &'static str)>,
}

/// Records the identifiers and qualified names on one line. `separator`
/// joins path segments: `.` for most languages, `\` for PHP.
fn scan_names(line: &str, line_no: usize, family: Family, facts: &mut SourceFacts) {
    let separator = if family == Family::Php { b'\\' } else { b'.' };
    let bytes = line.as_bytes();
    let ident_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    let mut at = 0;
    while at < bytes.len() {
        if !ident_start(bytes[at]) || (at > 0 && bytes[at - 1].is_ascii_digit()) {
            at += 1;
            continue;
        }
        let mut segments: Vec<&str> = Vec::new();
        loop {
            let start = at;
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                at += 1;
            }
            segments.push(&line[start..at]);
            if at + 1 < bytes.len() && bytes[at] == separator && ident_start(bytes[at + 1]) {
                at += 1;
                continue;
            }
            break;
        }
        // Elixir module paths are their capitalized segments, and only the
        // whole path names a module: `Acme.Calc.add` names `Acme.Calc`, not
        // `Acme`. Its last segment is the token, qualified by the others.
        if family == Family::Elixir {
            let modules = segments
                .iter()
                .take_while(|segment| segment.starts_with(|c: char| c.is_ascii_uppercase()))
                .count();
            if modules == 0 {
                continue;
            }
            let last = segments[modules - 1];
            facts.tokens.entry(last.to_owned()).or_insert(line_no);
            if modules > 1 {
                let qualifier = segments[..modules - 1].join(".");
                let list = facts.qualified.entry(last.to_owned()).or_default();
                if !list.contains(&qualifier) {
                    list.push(qualifier);
                }
            }
            continue;
        }
        for (position, segment) in segments.iter().enumerate() {
            facts.tokens.entry((*segment).to_owned()).or_insert(line_no);
            if position > 0 {
                let qualifier = segments[..position].join(".");
                let list = facts.qualified.entry((*segment).to_owned()).or_default();
                if !list.contains(&qualifier) {
                    list.push(qualifier);
                }
            }
        }
    }
    // Grouped imports name each member with the shared prefix:
    // PHP `use Acme\{Tax, Fee as F};`, Elixir `alias Acme.{Tax, Fee}`.
    let open = if family == Family::Php { "\\{" } else { ".{" };
    if matches!(family, Family::Php | Family::Elixir)
        && let Some((head, tail)) = line.split_once(open)
    {
        let prefix: String = head
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '\\' || c == '.'))
            .next()
            .unwrap_or("")
            .trim_start_matches('\\')
            .replace('\\', ".");
        let inner = tail.split('}').next().unwrap_or("");
        for member in inner.split(',') {
            let name = member.split_whitespace().next().unwrap_or("");
            let name = name.trim_start_matches('\\').replace('\\', ".");
            if prefix.is_empty() || name.is_empty() {
                continue;
            }
            let (qualifier, last) = match name.rsplit_once('.') {
                Some((more, last)) => (format!("{prefix}.{more}"), last.to_owned()),
                None => (prefix.clone(), name.clone()),
            };
            facts.tokens.entry(last.clone()).or_insert(line_no);
            let list = facts.qualified.entry(last).or_default();
            if !list.contains(&qualifier) {
                list.push(qualifier);
            }
        }
    }
}

/// Words that follow a declaration keyword without being the declared name,
/// as in Kotlin `enum class Color` or C# `record struct Point`.
const DECLARATION_WORDS: &[&str] = &[
    "class",
    "struct",
    "interface",
    "enum",
    "record",
    "object",
    "trait",
    "fun",
    "data",
    "sealed",
    "abstract",
    "open",
    "static",
    "final",
    "readonly",
    "partial",
    "public",
    "private",
    "protected",
    "internal",
];

/// The name after a whole-word `keyword` on a line, such as `Money` in
/// `public final class Money implements Priced`.
fn declared_after(line: &str, keyword: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        if word != keyword {
            continue;
        }
        let next = words.next()?;
        let name: String = next
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        return (name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && !DECLARATION_WORDS.contains(&name.as_str()))
        .then_some(name);
    }
    None
}

/// A dotted or backslashed path at the start of `text`, as `a.b.C` (PHP
/// namespaces are written with dots here).
fn leading_path(text: &str) -> String {
    text.trim_start()
        .trim_start_matches('\\')
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '\\'))
        .next()
        .unwrap_or("")
        .trim_end_matches(['.', '\\'])
        .replace('\\', ".")
}

/// The SwiftPM target a file belongs to: the directory after `Sources` or
/// `Tests`, or its own directory outside them.
fn swift_target(file: &str) -> String {
    let parts: Vec<&str> = file.split('/').collect();
    for (at, part) in parts.iter().enumerate() {
        if (*part == "Sources" || *part == "Tests") && at + 2 < parts.len() {
            return parts[at + 1].to_owned();
        }
    }
    file_dir(file).to_owned()
}

/// What a file declares and names, read from its text.
fn source_facts(file: &str, family: Family, text: &str) -> SourceFacts {
    let mut facts = SourceFacts::default();
    let mut namespaces: Vec<String> = Vec::new();
    for (offset, raw) in text.lines().enumerate() {
        let line_no = offset + 1;
        let line = raw.trim();
        // A Swift `import` or a C# `using` of a namespace names a module or
        // namespace, not a type, though a type may share its name, as the
        // struct `Calc` in the module `Calc` does.
        let directive = match family {
            Family::Swift => {
                let rest = line.strip_prefix("@testable ").unwrap_or(line);
                let rest = rest.strip_prefix("@_exported ").unwrap_or(rest);
                rest.starts_with("import ")
            }
            Family::Dotnet => {
                let rest = line.strip_prefix("global ").unwrap_or(line);
                rest.strip_prefix("using ").is_some_and(|rest| {
                    !rest.starts_with("static ") && !rest.contains('=') && !rest.contains('(')
                })
            }
            _ => false,
        };
        if !directive {
            scan_names(raw, line_no, family, &mut facts);
        }
        if facts.dynamic.is_none()
            && let Some((_, marker)) = FRAMEWORK_MARKERS.iter().find(|(owner, marker)| {
                *owner == family
                    && line.find(marker).is_some_and(|at| {
                        // A marker word ends there: `@Service`, not `@ServiceLoader`.
                        let after = line[at + marker.len()..].chars().next();
                        marker.ends_with(['<', '(', '['])
                            || after.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                    })
            })
        {
            facts.dynamic = Some((line_no, marker));
        }
        match family {
            Family::Jvm => {
                if let Some(rest) = line.strip_prefix("package ") {
                    facts.scopes.push(leading_path(rest));
                } else if let Some(rest) = line.strip_prefix("import ") {
                    let rest = rest.strip_prefix("static ").unwrap_or(rest).trim();
                    if let Some(package) = rest.trim_end_matches(';').trim().strip_suffix(".*") {
                        facts.visible.push(leading_path(package));
                    }
                }
                for keyword in [
                    "class",
                    "interface",
                    "enum",
                    "record",
                    "@interface",
                    "object",
                ] {
                    if let Some(name) = declared_after(line, keyword) {
                        facts.declared.push(name);
                    }
                }
            }
            Family::Dotnet => {
                let directive = line.strip_prefix("global ").unwrap_or(line);
                if let Some(rest) = directive.strip_prefix("using ")
                    && rest.trim_end().ends_with(';')
                    && !rest.starts_with("var ")
                    && !rest.starts_with('(')
                {
                    let rest = rest.strip_prefix("static ").unwrap_or(rest);
                    // `using Alias = Acme.Calculator;` names its target.
                    let target = rest.split_once('=').map_or(rest, |(_, target)| target);
                    let path = leading_path(target);
                    if !path.is_empty() {
                        if line.starts_with("global ") {
                            facts.global_usings.push(path.clone());
                        }
                        facts.visible.push(path);
                    }
                } else if let Some(rest) = line.strip_prefix("namespace ") {
                    let name = leading_path(rest);
                    if !name.is_empty() {
                        // Nested block namespaces join their parents; count
                        // either reading, as braces are not followed here.
                        for outer in &namespaces {
                            facts.scopes.push(format!("{outer}.{name}"));
                        }
                        facts.scopes.push(name.clone());
                        namespaces.push(name);
                    }
                }
                for keyword in ["class", "struct", "interface", "enum", "record", "delegate"] {
                    if let Some(name) = declared_after(line, keyword) {
                        facts.declared.push(name);
                    }
                }
                // Extension methods: callers name the method, never its class.
                if line.contains("static ")
                    && line.contains("(this ")
                    && let Some((head, _)) = line.split_once("(this ")
                    && let Some(name) = head.split_whitespace().last()
                {
                    facts
                        .declared
                        .push(name.split('<').next().unwrap_or(name).to_owned());
                }
            }
            Family::Php => {
                if let Some(rest) = line.strip_prefix("namespace ") {
                    facts.scopes.push(leading_path(rest));
                }
                for keyword in ["class", "interface", "trait", "enum"] {
                    if let Some(name) = declared_after(line, keyword) {
                        facts.declared.push(name);
                    }
                }
            }
            Family::Elixir => {
                if let Some(rest) = line.strip_prefix("alias ") {
                    let path = leading_path(rest);
                    if !rest.contains('{') && !path.is_empty() {
                        let short = rest
                            .split_once("as:")
                            .map(|(_, alias)| leading_path(alias))
                            .unwrap_or_else(|| path.rsplit('.').next().unwrap_or(&path).to_owned());
                        facts.aliases.insert(short, path);
                    } else if let Some((head, tail)) = rest.split_once(".{") {
                        let prefix = leading_path(head);
                        for member in tail.split('}').next().unwrap_or("").split(',') {
                            let member = leading_path(member);
                            if let Some(short) = member.rsplit('.').next()
                                && !short.is_empty()
                            {
                                facts
                                    .aliases
                                    .insert(short.to_owned(), format!("{prefix}.{member}"));
                            }
                        }
                    }
                }
                // `defimpl Proto, for: Type`: calls through the protocol, or
                // with the type, reach the implementation.
                if let Some(rest) = line.strip_prefix("defimpl ") {
                    let head = rest.split(" do").next().unwrap_or(rest);
                    for part in head.split([',', '[', ']']) {
                        let part = part.trim().trim_start_matches("for:").trim();
                        let path = leading_path(part);
                        if path.starts_with(|c: char| c.is_ascii_uppercase()) {
                            facts.declared.push(path);
                        }
                    }
                }
            }
            Family::Swift => {
                let rest = line.strip_prefix("@testable ").unwrap_or(line);
                let rest = rest.strip_prefix("@_exported ").unwrap_or(rest);
                if let Some(rest) = rest.strip_prefix("import ") {
                    // `import struct Calc.Box` imports from the module `Calc`.
                    let words: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(module) = words.last() {
                        let module = module.split('.').next().unwrap_or(module);
                        facts.visible.push(module.to_owned());
                    }
                }
            }
        }
    }
    match family {
        Family::Swift => facts.scopes.push(swift_target(file)),
        Family::Elixir => {}
        _ if facts.scopes.is_empty() => facts.scopes.push(String::new()),
        _ => {}
    }
    facts
}

/// Static references between C#, Java, Kotlin, PHP, Elixir and Swift files:
/// a file links to another when it names a type, function or module the other
/// declares and can see it, through its package, namespace, module or an
/// import, or writes the name qualified.
#[derive(Default)]
pub struct TypeGraph {
    /// `declaring file -> [files that name what it declares]`.
    pub refs: BTreeMap<String, Vec<ModuleEdge>>,
    /// Files a framework loads by reflection or convention, with the marker.
    pub dynamic: Vec<(String, usize, &'static str)>,
}

impl TypeGraph {
    pub fn build(workspace: &Workspace, index: &Index) -> Self {
        let mut graph = Self::default();
        let files: Vec<(&String, Family)> = index
            .files
            .keys()
            .filter_map(|file| Some((file, Family::of(file)?)))
            .collect();
        // What the index records each file declaring, as names below the
        // namespaces it also records: C# `Acme.App::Calculator` is
        // `Calculator` in `Acme.App`.
        let mut modules = HashMap::<&str, Vec<&str>>::new();
        for definition in &index.definitions {
            let file = definition.location.file.as_str();
            if definition.kind == "module"
                && matches!(Family::of(file), Some(Family::Dotnet | Family::Php))
            {
                modules.entry(file).or_default().push(name(definition));
            }
        }
        let mut indexed = HashMap::<&str, Vec<String>>::new();
        let mut namespaces = HashMap::<&str, Vec<String>>::new();
        for definition in &index.definitions {
            let file = definition.location.file.as_str();
            let Some(family) = Family::of(file) else {
                continue;
            };
            if matches!(definition.kind.as_str(), "file" | "import" | "imports") {
                continue;
            }
            let qualified = name(definition);
            if family == Family::Elixir {
                if matches!(definition.kind.as_str(), "module" | "protocol") {
                    indexed
                        .entry(file)
                        .or_default()
                        .push(qualified.replace("::", "."));
                }
                continue;
            }
            if definition.kind == "module" {
                namespaces
                    .entry(file)
                    .or_default()
                    .push(qualified.replace("::", ".").replace('\\', "."));
                continue;
            }
            let below = modules
                .get(file)
                .into_iter()
                .flatten()
                .filter_map(|module| {
                    qualified
                        .strip_prefix(*module)
                        .and_then(|rest| rest.strip_prefix("::"))
                })
                .min_by_key(|rest| rest.len())
                .unwrap_or(qualified);
            indexed.entry(file).or_default().push(below.to_owned());
        }
        let mut facts: Vec<SourceFacts> = Vec::with_capacity(files.len());
        let mut global_usings = BTreeSet::<String>::new();
        for (file, family) in &files {
            let text = read_source(workspace, file).unwrap_or_default();
            let mut fact = source_facts(file, *family, &text);
            if let Some(list) = namespaces.get(file.as_str()) {
                for namespace in list {
                    if !fact.scopes.contains(namespace) {
                        fact.scopes.push(namespace.clone());
                    }
                }
                fact.scopes.retain(|scope| !scope.is_empty());
            }
            global_usings.extend(fact.global_usings.iter().cloned());
            if let Some((line, marker)) = fact.dynamic
                && !is_polyglot_test_file(file)
            {
                graph.dynamic.push(((*file).clone(), line, marker));
            }
            facts.push(fact);
        }
        // Project files add global usings too: `<Using Include="Acme.Core" />`.
        for file in index.files.keys().filter(|file| file.ends_with(".csproj")) {
            let Some(text) = read_source(workspace, file) else {
                continue;
            };
            for part in text.split("<Using ").skip(1) {
                if let Some(rest) = part.split("Include=\"").nth(1)
                    && let Some(value) = rest.split('"').next()
                {
                    global_usings.insert(value.to_owned());
                }
            }
        }
        // Declared names: (family, name) -> [(file index, scopes)].
        let mut declared = HashMap::<(Family, String), Vec<usize>>::new();
        for (at, (file, family)) in files.iter().enumerate() {
            let mut names = BTreeSet::<String>::new();
            let records = indexed.get(file.as_str()).map_or(&[][..], Vec::as_slice);
            let types: HashSet<&str> = records
                .iter()
                .filter(|name| !name.contains("::"))
                .map(String::as_str)
                .collect();
            for record in records {
                if *family == Family::Elixir {
                    names.insert(record.clone());
                    continue;
                }
                let mut parts = record.split("::");
                let first = parts.next().unwrap_or_default();
                names.insert(first.to_owned());
                // Swift extension members: callers name the member, not
                // always the extended type, such as `mySum` on a Collection.
                if *family == Family::Swift
                    && !types.contains(first)
                    && let Some(last) = record.rsplit("::").next()
                {
                    names.insert(last.to_owned());
                }
            }
            if *family == Family::Jvm && file.ends_with(".kt") {
                // Kotlin top-level functions compile into `<File>Kt` for Java callers.
                let stem = file_name(file).trim_end_matches(".kt");
                names.insert(format!("{stem}Kt"));
            }
            names.extend(facts[at].declared.iter().cloned());
            for name in names {
                if name.is_empty() {
                    continue;
                }
                declared.entry((*family, name)).or_default().push(at);
            }
        }
        for (from, (file, family)) in files.iter().enumerate() {
            let fact = &facts[from];
            let mut visible: HashSet<&str> = fact.visible.iter().map(String::as_str).collect();
            match family {
                Family::Dotnet => {
                    visible.insert("");
                    visible.extend(global_usings.iter().map(String::as_str));
                    for scope in &fact.scopes {
                        visible.insert(scope);
                        // Code in `Acme.App.Tests` sees `Acme.App` and `Acme`.
                        let mut rest = scope.as_str();
                        while let Some((outer, _)) = rest.rsplit_once('.') {
                            visible.insert(outer);
                            rest = outer;
                        }
                    }
                }
                Family::Php | Family::Elixir => {
                    visible.insert("");
                    visible.extend(fact.scopes.iter().map(String::as_str));
                }
                Family::Jvm | Family::Swift => {
                    visible.extend(fact.scopes.iter().map(String::as_str));
                }
            }
            let mut seen = HashSet::<usize>::new();
            let mut tokens: Vec<(&String, &usize)> = fact.tokens.iter().collect();
            tokens.sort_by_key(|(token, line)| (**line, token.as_str()));
            for (token, line) in tokens {
                let Some(owners) = declared.get(&(*family, token.clone())) else {
                    continue;
                };
                for &owner in owners {
                    if owner == from || seen.contains(&owner) {
                        continue;
                    }
                    let (owner_file, _) = files[owner];
                    let owner_facts = &facts[owner];
                    let (scopes, short) = if *family == Family::Elixir {
                        // An Elixir module `Acme.Calc` is `Calc` under `Acme`.
                        match token.rsplit_once('.') {
                            Some((scope, short)) => (vec![scope.to_owned()], short),
                            None => (vec![String::new()], token.as_str()),
                        }
                    } else {
                        (owner_facts.scopes.clone(), token.as_str())
                    };
                    let qualifiers = fact.qualified.get(short);
                    let bound = scopes.iter().any(|scope| {
                        visible.contains(scope.as_str())
                            || qualifiers.is_some_and(|list| {
                                list.iter().any(|qualifier| {
                                    scope == qualifier || scope.ends_with(&format!(".{qualifier}"))
                                })
                            })
                    });
                    if bound {
                        seen.insert(owner);
                        graph
                            .refs
                            .entry(owner_file.clone())
                            .or_default()
                            .push(ModuleEdge {
                                from: (*file).clone(),
                                line: *line,
                                kind: "names",
                            });
                    }
                }
            }
            // Elixir modules are named whole: `Acme.Calc.add` or, after
            // `alias Acme.Calc`, `Calc.add`.
            if *family == Family::Elixir {
                let mut names = Vec::<(usize, String)>::new();
                for (alias, target) in &fact.aliases {
                    if let Some(&line) = fact.tokens.get(alias) {
                        names.push((line, target.clone()));
                    }
                }
                for (short, qualifiers) in &fact.qualified {
                    let line = fact.tokens.get(short).copied().unwrap_or(1);
                    for qualifier in qualifiers {
                        let (head, rest) = match qualifier.split_once('.') {
                            Some((head, rest)) => (head, Some(rest)),
                            None => (qualifier.as_str(), None),
                        };
                        // `Billing.Invoice` after `alias Acme.Billing`.
                        let full = match (fact.aliases.get(head), rest) {
                            (Some(target), Some(rest)) => format!("{target}.{rest}.{short}"),
                            (Some(target), None) => format!("{target}.{short}"),
                            (None, _) => format!("{qualifier}.{short}"),
                        };
                        names.push((line, full));
                    }
                }
                names.sort();
                for (line, full) in names {
                    for &owner in declared.get(&(*family, full)).into_iter().flatten() {
                        if owner != from && seen.insert(owner) {
                            graph.refs.entry(files[owner].0.clone()).or_default().push(
                                ModuleEdge {
                                    from: (*file).clone(),
                                    line,
                                    kind: "names",
                                },
                            );
                        }
                    }
                }
            }
        }
        graph
    }

    /// Test files reached from `starts` through names, and the other files on
    /// the way. Unlike imports, a test file's names can be used by another
    /// test file, such as a base class, so the walk continues through them.
    pub fn reach_from(&self, starts: &[String]) -> ModuleReach {
        let mut reach = ModuleReach::default();
        let mut visited = HashSet::<&str>::with_capacity(starts.len().max(8));
        let mut queue = VecDeque::<(&str, String)>::new();
        for start in starts {
            if visited.insert(start.as_str()) {
                queue.push_back((start.as_str(), String::new()));
            }
        }
        while let Some((current, prefix_why)) = queue.pop_front() {
            for edge in self.refs.get(current).into_iter().flatten() {
                if !visited.insert(edge.from.as_str()) {
                    continue;
                }
                let why = join_why(
                    &prefix_why,
                    &format!("{} at {}:{} → {current}", edge.kind, edge.from, edge.line),
                );
                if is_polyglot_test_file(&edge.from) {
                    reach
                        .test_files
                        .insert(edge.from.clone(), (edge.line, why.clone()));
                } else {
                    reach.reached_files.insert(edge.from.clone());
                }
                queue.push_back((edge.from.as_str(), why));
            }
        }
        reach
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_repo(files: &[(&str, &str)]) -> (TempDir, Workspace, Index) {
        let dir = TempDir::new().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let workspace = Workspace::discover(Some(dir.path())).unwrap();
        let index = Index::open(&workspace).unwrap();
        (dir, workspace, index)
    }

    #[test]
    fn js_ts_indexed_test_blocks_map_direct_calls_and_suggest_runner_command() {
        let (_dir, workspace, index) = write_repo(&[
            ("package.json", r#"{"devDependencies":{"vitest":"2.0.0"}}"#),
            (
                "src/calc.ts",
                "export function calcTax(cents: number): number {\n  return cents * 0.2;\n}\nexport function other(): number { return 1; }\n",
            ),
            (
                "src/calc.test.ts",
                concat!(
                    "import { describe, it, expect } from 'vitest';\n",
                    "import { calcTax, other } from './calc';\n",
                    "describe('calc', () => {\n",
                    "  it('computes tax', () => {\n",
                    "    expect(calcTax(100)).toBe(20);\n",
                    "  });\n",
                    "  it('does other', () => {\n",
                    "    expect(other()).toBe(1);\n",
                    "  });\n",
                    "});\n",
                ),
            ),
        ]);
        let seeds = resolve(&index, "calcTax").unwrap().into_seeds();
        let walk = walk(&index, &seeds, 3);
        let (found_tests, found_files, notes) =
            tests(&workspace, &index, &seeds, &BTreeSet::new(), &walk);
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        assert_eq!(test_names, ["\"calc\"::\"computes tax\""]);
        assert!(found_files.is_empty());
        assert!(notes.is_empty(), "{notes:?}");
        let (cmds, left) = commands(&workspace, &index, &found_tests, &found_files);
        assert_eq!(left, 0);
        assert_eq!(cmds, ["npx vitest run src/calc.test.ts"]);
    }

    #[test]
    fn js_barrel_reexport_and_dynamic_import_widen_to_full_test_file() {
        let (_dir, workspace, index) = write_repo(&[
            ("package.json", r#"{"scripts":{"test":"bun test"}}"#),
            (
                "src/tax.ts",
                "export function vat(n: number) { return n / 5; }\n",
            ),
            (
                "src/index.ts",
                "export { vat as computeVat } from './tax';\n",
            ),
            (
                "src/barrel.test.ts",
                concat!(
                    "import { computeVat } from './index';\n",
                    "describe('barrel', () => {\n",
                    "  it('uses alias', () => { computeVat(100); });\n",
                    "  it('other case', () => { computeVat(200); });\n",
                    "});\n",
                ),
            ),
            (
                "src/dynamic.test.ts",
                concat!(
                    "test('loads lazily', async () => {\n",
                    "  const mod = await import('./tax');\n",
                    "  mod.vat(10);\n",
                    "});\n",
                ),
            ),
        ]);
        let seeds = resolve(&index, "vat").unwrap().into_seeds();
        let walk = walk(&index, &seeds, 3);
        let (found_tests, found_files, _notes) =
            tests(&workspace, &index, &seeds, &BTreeSet::new(), &walk);
        // Both files were reached through barrel re-export / dynamic import, so
        // they widen conservatively to full test files.
        assert!(found_tests.is_empty(), "{found_tests:?}");
        assert!(
            found_files.contains_key("src/barrel.test.ts"),
            "{found_files:?}"
        );
        assert!(
            found_files.contains_key("src/dynamic.test.ts"),
            "{found_files:?}"
        );
        let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);
        assert_eq!(cmds, ["bun test src/barrel.test.ts src/dynamic.test.ts"]);
    }

    #[test]
    fn js_computed_dynamic_import_and_shared_setup_emit_conservative_notes() {
        let (_dir, workspace, index) = write_repo(&[
            (
                "jest.config.js",
                "module.exports = { setupFilesAfterEnv: ['./src/custom-setup.ts'] };\n",
            ),
            ("src/custom-setup.ts", "export function initTestEnv() {}\n"),
            (
                "src/plugins/billing.ts",
                "export function run() { return 1; }\n",
            ),
            (
                "src/loader.ts",
                "export async function loadPlugin(name: string) {\n  return await import(`./plugins/${name}`);\n}\n",
            ),
        ]);
        let plugin_seeds = resolve(&index, "src/plugins/billing.ts")
            .unwrap()
            .into_seeds();
        let plugin_walk = walk(&index, &plugin_seeds, 3);
        let (_, _, plugin_notes) = tests(
            &workspace,
            &index,
            &plugin_seeds,
            &BTreeSet::new(),
            &plugin_walk,
        );
        assert!(
            plugin_notes
                .iter()
                .any(|n| n.contains("Computed dynamic import at src/loader.ts:2")),
            "{plugin_notes:?}"
        );

        let setup_seeds = resolve(&index, "src/custom-setup.ts").unwrap().into_seeds();
        let setup_walk = walk(&index, &setup_seeds, 3);
        let (_, _, setup_notes) = tests(
            &workspace,
            &index,
            &setup_seeds,
            &BTreeSet::new(),
            &setup_walk,
        );
        assert!(
            setup_notes
                .iter()
                .any(|n| n.contains("referenced by runner config jest.config.js")),
            "{setup_notes:?}"
        );
    }

    #[test]
    fn ruby_rspec_test_blocks_map_by_subject_method_and_require_relative() {
        let (_dir, workspace, index) = write_repo(&[
            ("Gemfile", "gem 'rspec'\n"),
            (
                "lib/billing/order.rb",
                concat!(
                    "module Billing\n",
                    "  class Order\n",
                    "    def total(cents)\n",
                    "      cents + 10\n",
                    "    end\n",
                    "    def refund(cents)\n",
                    "      cents\n",
                    "    end\n",
                    "  end\n",
                    "end\n",
                ),
            ),
            (
                "spec/billing/order_spec.rb",
                concat!(
                    "require_relative '../../lib/billing/order'\n",
                    "RSpec.describe Billing::Order do\n",
                    "  describe '#total' do\n",
                    "    it 'adds fee' do\n",
                    "      expect(described_class.new.total(100)).to eq(110)\n",
                    "    end\n",
                    "  end\n",
                    "  describe '#refund' do\n",
                    "    it 'returns cents' do\n",
                    "      expect(described_class.new.refund(50)).to eq(50)\n",
                    "    end\n",
                    "  end\n",
                    "end\n",
                ),
            ),
        ]);
        let seeds = resolve(&index, "Billing::Order::total")
            .unwrap()
            .into_seeds();
        let walk = walk(&index, &seeds, 3);
        let (found_tests, found_files, _notes) =
            tests(&workspace, &index, &seeds, &BTreeSet::new(), &walk);
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        assert!(
            test_names
                .iter()
                .any(|n| *n == "\"Billing::Order\"::\"#total\"::\"adds fee\""
                    || *n == "\"Billing::Order\"::\"#total\""),
            "{test_names:?}"
        );
        assert!(
            !test_names.iter().any(|n| n.contains("#refund")),
            "{test_names:?}"
        );
        let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);
        assert_eq!(cmds, ["bundle exec rspec spec/billing/order_spec.rb"]);
    }

    #[test]
    fn type_graph_links_files_by_the_types_and_modules_they_name() {
        let (_dir, workspace, index) = write_repo(&[
            // C#: a namespace directive names no type. Placed under `dotnet/` so
            // `dotnet/tests/` does not collide with Swift's `Tests/` on
            // case-insensitive file systems (macOS APFS, Windows NTFS).
            (
                "dotnet/src/Calc.cs",
                "namespace Acme;\n\npublic class Calc\n{\n    public int Add(int a, int b) => a + b;\n}\n",
            ),
            (
                "dotnet/src/Fee.cs",
                "namespace Acme;\n\npublic class Fee\n{\n    public int Flat() => 1;\n}\n",
            ),
            (
                "dotnet/tests/CalcTests.cs",
                "using Xunit;\nusing Acme;\n\nnamespace Acme.Tests;\n\npublic class CalcTests\n{\n    [Fact]\n    public void Adds() => Assert.Equal(2, new Calc().Add(1, 1));\n}\n",
            ),
            // Swift: importing a module names none of its types.
            (
                "Sources/Calc/Calc.swift",
                "public struct Calc {\n    public init() {}\n}\n",
            ),
            (
                "Sources/Calc/Fee.swift",
                "public struct Fee {\n    public init() {}\n}\n",
            ),
            (
                "Tests/CalcTests/FeeTests.swift",
                "import XCTest\n@testable import Calc\n\nfinal class FeeTests: XCTestCase {\n    func testFlat() {\n        _ = Fee()\n    }\n}\n",
            ),
            // Elixir: a module is named by its whole path, or by its alias.
            (
                "lib/calc.ex",
                "defmodule Calc do\n  def add(a, b), do: a + b\nend\n",
            ),
            (
                "lib/calc/fmt.ex",
                "defmodule Calc.Fmt do\n  def show(x), do: to_string(x)\nend\n",
            ),
            (
                "test/calc/fmt_test.exs",
                "defmodule Calc.FmtTest do\n  use ExUnit.Case\n\n  test \"shows\" do\n    assert Calc.Fmt.show(1) == \"1\"\n  end\nend\n",
            ),
            (
                "test/alias_test.exs",
                "defmodule AliasTest do\n  use ExUnit.Case\n  alias Calc.Fmt\n\n  test \"shows\" do\n    assert Fmt.show(1) == \"1\"\n  end\nend\n",
            ),
        ]);
        let graph = TypeGraph::build(&workspace, &index);
        let from = |declaring: &str| -> Vec<&str> {
            let mut files: Vec<&str> = graph
                .refs
                .get(declaring)
                .into_iter()
                .flatten()
                .map(|edge| edge.from.as_str())
                .collect();
            files.sort_unstable();
            files.dedup();
            files
        };
        assert_eq!(from("dotnet/src/Calc.cs"), ["dotnet/tests/CalcTests.cs"]);
        assert!(
            from("dotnet/src/Fee.cs").is_empty(),
            "{:?}",
            from("dotnet/src/Fee.cs")
        );
        assert_eq!(
            from("Sources/Calc/Fee.swift"),
            ["Tests/CalcTests/FeeTests.swift"]
        );
        assert!(
            from("Sources/Calc/Calc.swift").is_empty(),
            "{:?}",
            from("Sources/Calc/Calc.swift")
        );
        assert_eq!(
            from("lib/calc/fmt.ex"),
            ["test/alias_test.exs", "test/calc/fmt_test.exs"]
        );
        assert!(from("lib/calc.ex").is_empty(), "{:?}", from("lib/calc.ex"));
    }

    fn write_canonical_repo(files: &[(&str, &str)]) -> (TempDir, Workspace, Index) {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let workspace = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&workspace).unwrap();
        (dir, workspace, index)
    }

    #[test]
    fn js_graph_resolves_tsconfig_and_jsconfig_aliases_direct_and_through_barrels() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "tsconfig.base.json",
                concat!(
                    "{\n",
                    "  // Base config with JSONC comments & trailing commas\n",
                    "  \"compilerOptions\": {\n",
                    "    \"baseUrl\": \".\",\n",
                    "    \"paths\": {\n",
                    "      \"@/*\": [\"src/*\"],\n",
                    "      \"~/*\": [\"app/*\"],\n",
                    "    },\n",
                    "  },\n",
                    "}\n",
                ),
            ),
            (
                "tsconfig.json",
                "{\n  /* inherits baseUrl + paths */\n  \"extends\": \"./tsconfig.base.json\",\n}\n",
            ),
            (
                "src/services/orders.ts",
                "export function computeOrder(n: number) { return n * 2; }\n",
            ),
            (
                "src/services/index.ts",
                "export * from '@/services/orders';\n",
            ),
            (
                "src/tax.ts",
                "export function vat(n: number) { return n / 5; }\n",
            ),
            (
                "app/worker.ts",
                "export function runJob() { return true; }\n",
            ),
            (
                "tests/orders.test.ts",
                concat!(
                    "import {\n",
                    "  computeOrder,\n",
                    "} from '@/services';\n",
                    "test('orders', () => { computeOrder(10); });\n",
                ),
            ),
            (
                "tests/tax.test.ts",
                "import { vat } from '@/tax';\ntest('tax', () => { vat(100); });\n",
            ),
            (
                "tests/worker.test.ts",
                "test('worker', async () => {\n  const m = await import('~/worker');\n  m.runJob();\n});\n",
            ),
            // Nested package with `jsconfig.json`.
            (
                "packages/web/jsconfig.json",
                "{\"compilerOptions\":{\"baseUrl\":\".\",\"paths\":{\"@web/*\":[\"src/*\"]}}}\n",
            ),
            (
                "packages/web/src/fmt.js",
                "export function fmt(x) { return String(x); }\n",
            ),
            (
                "packages/web/src/index.js",
                "export { fmt } from '@web/fmt';\n",
            ),
            (
                "packages/web/tests/fmt.test.js",
                "import { fmt } from '@web/index';\ntest('fmt', () => { fmt(1); });\n",
            ),
        ]);

        let graph = JsGraph::build(&workspace, &index);
        assert!(
            graph.alias_imports.is_empty(),
            "all configured aliases should resolve: {:?}",
            graph.alias_imports
        );
        assert!(
            graph.unresolved_reexports.is_empty(),
            "all alias barrel re-exports should resolve: {:?}",
            graph.unresolved_reexports
        );

        let orders_reach = graph.reach_from(&index, &["src/services/orders.ts".to_owned()]);
        assert!(
            orders_reach.test_files.contains_key("tests/orders.test.ts"),
            "{:?}",
            orders_reach.test_files
        );
        assert!(
            orders_reach.alias_barrels.is_empty(),
            "{:?}",
            orders_reach.alias_barrels
        );
        assert!(
            orders_reach.unresolved_barrels.is_empty(),
            "{:?}",
            orders_reach.unresolved_barrels
        );

        // Direct alias import through `tsconfig.json` `extends` is tracked even when
        // `index` did not expand `extends`.
        let tax_reach = graph.reach_from(&index, &["src/tax.ts".to_owned()]);
        assert!(
            tax_reach.test_files.contains_key("tests/tax.test.ts"),
            "{:?}",
            tax_reach.test_files
        );

        // Dynamic `import('~/worker')` resolves via `~/* -> app/*`.
        let worker_reach = graph.reach_from(&index, &["app/worker.ts".to_owned()]);
        assert!(
            worker_reach.test_files.contains_key("tests/worker.test.ts"),
            "{:?}",
            worker_reach.test_files
        );

        // Nested `jsconfig.json` resolves `@web/*` cleanly.
        let web_reach = graph.reach_from(&index, &["packages/web/src/fmt.js".to_owned()]);
        assert!(
            web_reach
                .test_files
                .contains_key("packages/web/tests/fmt.test.js"),
            "{:?}",
            web_reach.test_files
        );
        assert!(web_reach.alias_barrels.is_empty());
        assert!(web_reach.unresolved_barrels.is_empty());
    }

    #[test]
    fn js_graph_preserves_conservative_fallbacks_for_unresolved_aliases_reexports_and_computed_imports()
     {
        let (_dir, workspace, index) = write_canonical_repo(&[
            // Cyclic `extends` must terminate cleanly without overflowing.
            ("tsconfig.a.json", "{\"extends\":\"./tsconfig.b.json\"}\n"),
            ("tsconfig.b.json", "{\"extends\":\"./tsconfig.a.json\"}\n"),
            (
                "tsconfig.json",
                "{\"extends\":\"./tsconfig.a.json\",\"compilerOptions\":{\"baseUrl\":\".\",\"paths\":{\"@/*\":[\"src/*\"]}}}\n",
            ),
            (
                "src/services/orders.ts",
                "export function computeOrder() { return 1; }\n",
            ),
            (
                "src/services/index.ts",
                "export * from './orders';\nexport * from '@/missing';\n",
            ),
            (
                "tests/unconfigured.test.ts",
                "import { computeOrder } from '~/services';\ntest('u', () => { computeOrder(); });\n",
            ),
            (
                "src/plugins/billing.ts",
                "export function run() { return 1; }\n",
            ),
            (
                "src/loader.ts",
                "export const load = (name: string) => import(`@/plugins/${name}`);\n",
            ),
            (
                "src/dynamic.ts",
                "export const loadAny = (expr: string) => import(expr);\n",
            ),
        ]);

        let graph = JsGraph::build(&workspace, &index);
        let reach = graph.reach_from(&index, &["src/services/orders.ts".to_owned()]);
        assert!(
            reach
                .alias_barrels
                .iter()
                .any(|(b, imp, _, spec)| b == "src/services/index.ts"
                    && imp == "tests/unconfigured.test.ts"
                    && spec == "~/services"),
            "unconfigured ~/services alias must still flag barrel: {:?}",
            reach.alias_barrels
        );
        assert!(
            reach
                .unresolved_barrels
                .iter()
                .any(|(b, _, spec)| b == "src/services/index.ts" && spec == "@/missing"),
            "missing alias target in barrel re-export must still flag unresolved: {:?}",
            reach.unresolved_barrels
        );

        let plugin_reach = graph.reach_from(&index, &["src/plugins/billing.ts".to_owned()]);
        assert!(
            plugin_reach
                .computed_hits
                .iter()
                .any(|(f, _, _, target)| f == "src/loader.ts"
                    && target == "src/plugins/billing.ts"),
            "computed alias template import must still hit: {:?}",
            plugin_reach.computed_hits
        );
        assert!(
            plugin_reach.computed_hits.iter().any(
                |(f, _, _, target)| f == "src/dynamic.ts" && target == "src/plugins/billing.ts"
            ),
            "computed import(expr) must still hit: {:?}",
            plugin_reach.computed_hits
        );
    }

    #[test]
    fn affected_cargo_commands_use_workspace_package_exact_and_keep_untruncated_names() {
        let long_test_name = "affected_long_workspace_test_name_exceeds_eighty_bytes_for_clean_ellipsis_and_full_filter";
        assert!(long_test_name.len() > NAME_BYTES);

        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                concat!(
                    "[workspace]\n",
                    "members = [\"crates/*\"]\n",
                    "exclude = [\"excluded/standalone\"]\n",
                    "[package]\n",
                    "name = \"ws_root\"\n",
                    "version = \"0.1.0\"\n",
                    "edition = \"2021\"\n",
                ),
            ),
            ("src/lib.rs", "pub fn root_calc(x: i32) -> i32 { x + 1 }\n"),
            ("tests/suite/main.rs", "mod cases;\n"),
            (
                "tests/suite/cases.rs",
                "#[test]\nfn suite_checks_root() { assert_eq!(ws_root::root_calc(2), 3); }\n",
            ),
            (
                "crates/member_a/Cargo.toml",
                "[package]\nname = \"member_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/member_a/src/lib.rs",
                &format!(
                    concat!(
                        "pub fn member_helper(x: i32) -> i32 {{ x * 2 }}\n",
                        "#[cfg(test)]\n",
                        "mod tests {{\n",
                        "    #[test]\n",
                        "    fn {long_test_name}() {{\n",
                        "        assert_eq!(super::member_helper(3), 6);\n",
                        "    }}\n",
                        "}}\n",
                    ),
                    long_test_name = long_test_name,
                ),
            ),
            (
                "crates/member_b/Cargo.toml",
                "[package]\nname = \"member_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/member_b/src/lib.rs",
                concat!(
                    "pub fn param_helper(x: i32) -> i32 { x + 5 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[rstest]\n",
                    "    #[case(1)]\n",
                    "    fn param_cases(#[case] v: i32) {\n",
                    "        assert!(super::param_helper(v) > 0);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "excluded/standalone/Cargo.toml",
                "[package]\nname = \"standalone\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "excluded/standalone/src/lib.rs",
                concat!(
                    "pub fn standalone_fn(x: i32) -> i32 { x + 10 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn standalone_works() { assert_eq!(super::standalone_fn(1), 11); }\n",
                    "}\n",
                ),
            ),
        ]);

        let run_for = |target: &str| {
            let seeds = resolve(&index, target).unwrap().into_seeds();
            let walk = walk(&index, &seeds, 3);
            let (found_tests, found_files, _) =
                tests(&workspace, &index, &seeds, &BTreeSet::new(), &walk);
            let section = test_section(&index, &found_tests, &found_files);
            let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);
            (section, cmds)
        };

        // 1. Workspace member emits `-p member_a -- ... --exact`, clips display
        //    with `…`, and preserves the FULL untruncated filter in `Run` and JSON.
        let (sec_a, cmds_a) = run_for("member_helper");
        let expected_a = format!("cargo test -p member_a -- tests::{long_test_name} --exact");
        assert_eq!(cmds_a, vec![expected_a]);
        assert!(
            sec_a.lines.iter().any(|l| l.contains("… [test]")),
            "expected ellipsis truncation in Tests display: {:?}",
            sec_a.lines
        );
        assert_eq!(
            sec_a.values[0]["name"].as_str(),
            Some(format!("tests::{long_test_name}").as_str()),
            "JSON test name must stay untruncated: {:?}",
            sec_a.values
        );

        // 2. Directory integration test in workspace root uses `-p ws_root --test suite -- ... --exact`.
        let (_, cmds_root) = run_for("root_calc");
        assert_eq!(
            cmds_root,
            vec!["cargo test -p ws_root --test suite -- cases::suite_checks_root --exact"]
        );

        // 3. Parameterized `#[rstest]` omits `--exact` while still emitting `-p member_b`.
        let (_, cmds_b) = run_for("param_helper");
        assert_eq!(cmds_b, vec!["cargo test -p member_b tests::param_cases"]);

        // 4. Excluded crate outside workspace falls back to `--manifest-path ... -- ... --exact`.
        let (_, cmds_excl) = run_for("standalone_fn");
        assert_eq!(
            cmds_excl,
            vec![
                "cargo test --manifest-path excluded/standalone/Cargo.toml -- tests::standalone_works --exact"
            ]
        );

        // 5. Single-package (non-workspace) root crate preserves compact single-test
        //    `cargo test <filter>` while adding `--exact` for multi-test runs.
        let (_single_dir, single_ws, single_idx) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn one(x: i32) -> i32 { x + 1 }\n",
                    "pub fn two(x: i32) -> i32 { x + 2 }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn checks_one() { assert_eq!(super::one(1), 2); }\n",
                    "    #[test]\n",
                    "    fn checks_two_a() { assert_eq!(super::two(1), 3); }\n",
                    "    #[test]\n",
                    "    fn checks_two_b() { assert_eq!(super::two(2), 4); }\n",
                    "}\n",
                ),
            ),
        ]);
        let one_seeds = resolve(&single_idx, "one").unwrap().into_seeds();
        let one_walk = walk(&single_idx, &one_seeds, 3);
        let (one_tests, one_files, _) = tests(
            &single_ws,
            &single_idx,
            &one_seeds,
            &BTreeSet::new(),
            &one_walk,
        );
        let (one_cmds, _) = commands(&single_ws, &single_idx, &one_tests, &one_files);
        assert_eq!(one_cmds, vec!["cargo test tests::checks_one"]);

        let two_seeds = resolve(&single_idx, "two").unwrap().into_seeds();
        let two_walk = walk(&single_idx, &two_seeds, 3);
        let (two_tests, two_files, _) = tests(
            &single_ws,
            &single_idx,
            &two_seeds,
            &BTreeSet::new(),
            &two_walk,
        );
        let (two_cmds, _) = commands(&single_ws, &single_idx, &two_tests, &two_files);
        assert_eq!(
            two_cmds,
            vec!["cargo test -- tests::checks_two_a tests::checks_two_b --exact"]
        );
    }

    #[test]
    fn affected_expands_file_backed_rust_module_and_leaves_inline_mod_untouched() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"mod_affected\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub mod read_gate;\n",
                    "pub mod agents;\n",
                    "pub mod inline_only {\n",
                    "    pub fn inner() -> usize { 1 }\n",
                    "}\n",
                ),
            ),
            (
                "src/read_gate.rs",
                concat!(
                    "pub fn helper() -> usize { 42 }\n",
                    "pub fn evaluate() -> usize { helper() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn unit_evaluate() { assert_eq!(super::evaluate(), 42); }\n",
                    "}\n",
                ),
            ),
            (
                "src/agents.rs",
                concat!(
                    "pub fn handle_read() -> usize { crate::read_gate::evaluate() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    #[test]\n",
                    "    fn agent_calls_read_gate() { assert_eq!(super::handle_read(), 42); }\n",
                    "}\n",
                ),
            ),
        ]);

        let resolved = resolve(&index, "read_gate").unwrap();
        let (seeds, module_files) = match resolved {
            ResolvedTarget::RustModule {
                root_file,
                files,
                seeds,
                member_count,
                ..
            } => {
                assert_eq!(root_file, "src/read_gate.rs");
                assert!(member_count >= 3, "expected backing definitions");
                (seeds, files)
            }
            _ => panic!("expected file-backed RustModule resolution for read_gate"),
        };

        let walk = walk_from_excluding(&index, &seeds, &BTreeSet::new(), &module_files, 3, true);
        let dist1_names: Vec<&str> = walk
            .levels
            .first()
            .into_iter()
            .flatten()
            .filter_map(|reach| match reach.dependent {
                Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                Dependent::Scope(_) => None,
            })
            .collect();
        assert!(
            dist1_names.contains(&"agents::handle_read"),
            "expected agents::handle_read as Distance 1 dependent: {dist1_names:?}"
        );
        assert!(
            !dist1_names.iter().any(|n| n.starts_with("read_gate::")),
            "internal module items must not appear as external dependents: {dist1_names:?}"
        );

        let (found_tests, found_files, _) =
            tests(&workspace, &index, &seeds, &BTreeSet::new(), &walk);
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        assert!(
            test_names.contains(&"read_gate::tests::unit_evaluate"),
            "expected in-module unit test: {test_names:?}"
        );
        assert!(
            test_names.contains(&"agents::tests::agent_calls_read_gate"),
            "expected external agent test: {test_names:?}"
        );
        let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);
        assert_eq!(
            cmds,
            vec![
                "cargo test -- read_gate::tests::unit_evaluate agents::tests::agent_calls_read_gate --exact"
            ]
        );

        // Inline `mod inline_only { ... }` stays a plain Symbol target.
        assert!(
            matches!(
                resolve(&index, "inline_only").unwrap(),
                ResolvedTarget::Symbol { .. }
            ),
            "inline Rust module must remain ResolvedTarget::Symbol"
        );
    }

    #[test]
    fn affected_traces_proto_graphql_prisma_and_sql_cross_language_dependents_and_tests() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"idl_sql_affected\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "proto/common.proto",
                "syntax = \"proto3\";\nmessage Money { int64 nanos = 1; }\n",
            ),
            (
                "proto/orders.proto",
                concat!(
                    "syntax = \"proto3\";\n",
                    "import \"proto/common.proto\";\n",
                    "message CreateOrderRequest { Money total = 1; }\n",
                    "message ProtoOrder { string id = 1; Money total = 2; }\n",
                    "service OrderService {\n",
                    "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n",
                    "}\n",
                ),
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub fn submit_order(req: pb::CreateOrderRequest) -> pb::ProtoOrder {\n",
                    "    pb::OrderServiceClient::CreateOrder(req)\n",
                    "}\n",
                    "#[test]\n",
                    "fn test_submit_order() {\n",
                    "    let _ = submit_order(todo!());\n",
                    "}\n",
                ),
            ),
            (
                "schema/base.graphql",
                "type BillingCurrency { code: String! }\n",
            ),
            (
                "schema/ops.gql",
                concat!(
                    "type BillingInvoice { id: ID!, currency: BillingCurrency! }\n",
                    "type Query { billingInvoice(id: ID!): BillingInvoice }\n",
                ),
            ),
            (
                "prisma/customer.prisma",
                "model AccountHolder { id Int @id }\n",
            ),
            (
                "prisma/orders.prisma",
                concat!(
                    "model PurchaseLedger {\n",
                    "  id       Int           @id\n",
                    "  holderId Int\n",
                    "  holder   AccountHolder @relation(fields: [holderId], references: [id])\n",
                    "}\n",
                ),
            ),
            (
                "web/package.json",
                "{\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
            ),
            (
                "web/handlers.ts",
                concat!(
                    "import { PrismaClient } from '@prisma/client';\n",
                    "export function resolveInvoice(resolver: QueryResolver, id: string) {\n",
                    "  return resolver.billingInvoice(id);\n",
                    "}\n",
                    "export function findLedger(prisma: PrismaClient, id: number) {\n",
                    "  return prisma.purchaseLedger.findUnique({ where: { id } });\n",
                    "}\n",
                ),
            ),
            (
                "web/handlers.test.ts",
                concat!(
                    "import { resolveInvoice, findLedger } from './handlers';\n",
                    "it('resolves invoice', () => { resolveInvoice({} as any, '1'); });\n",
                    "it('finds ledger', () => { findLedger({} as any, 1); });\n",
                ),
            ),
            (
                "db/schema.sql",
                concat!(
                    "CREATE TYPE order_status AS ENUM ('pending', 'paid');\n",
                    "CREATE TABLE purchase_orders (\n",
                    "  order_id INTEGER PRIMARY KEY,\n",
                    "  status order_status NOT NULL\n",
                    ");\n",
                ),
            ),
            (
                "db/relations.sql",
                concat!(
                    "CREATE TABLE order_items (\n",
                    "  item_id INTEGER PRIMARY KEY,\n",
                    "  order_id INTEGER REFERENCES purchase_orders(order_id)\n",
                    ");\n",
                    "CREATE MATERIALIZED VIEW active_orders AS\n",
                    "SELECT o.order_id, i.item_id\n",
                    "FROM purchase_orders o\n",
                    "JOIN order_items i ON i.order_id = o.order_id;\n",
                    "CREATE FUNCTION audit_order_change() RETURNS TRIGGER AS $$\n",
                    "BEGIN\n",
                    "  RETURN NEW;\n",
                    "END;\n",
                    "$$ LANGUAGE plpgsql;\n",
                    "CREATE TRIGGER trg_audit_orders\n",
                    "AFTER INSERT ON purchase_orders\n",
                    "FOR EACH ROW\n",
                    "EXECUTE FUNCTION audit_order_change();\n",
                ),
            ),
            (
                "db/migrations/002_idx.sql",
                concat!(
                    "ALTER TABLE IF EXISTS ONLY purchase_orders ADD COLUMN note TEXT;\n",
                    "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_orders_note ON ONLY purchase_orders (note);\n",
                ),
            ),
            (
                "backend/repo.py",
                concat!(
                    "def query_orders(db):\n",
                    "    return db.execute('SELECT order_id FROM active_orders')\n",
                ),
            ),
            (
                "backend/test_orders.py",
                concat!(
                    "from backend.repo import query_orders\n",
                    "def test_query_orders():\n",
                    "    assert query_orders(None) is not None\n",
                ),
            ),
        ]);

        // 1. `affected proto/common.proto` traces cross-file `.proto` dependents + Rust caller + test,
        //    and finds the test even when `--depth 1` stops before `src/lib.rs`!
        let proto_seeds = resolve(&index, "proto/common.proto").unwrap().into_seeds();
        let proto_walk = walk(&index, &proto_seeds, 3);
        let proto_reached: Vec<&str> = proto_walk
            .levels
            .iter()
            .flatten()
            .filter_map(|r| match r.dependent {
                Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                Dependent::Scope(_) => None,
            })
            .collect();
        for expected in [
            "ProtoOrder",
            "CreateOrderRequest",
            "OrderService::CreateOrder",
            "submit_order",
            "test_submit_order",
        ] {
            assert!(
                proto_reached.contains(&expected),
                "affected proto/common.proto missed {expected} in {proto_reached:?}"
            );
        }
        let shallow_walk = walk(&index, &proto_seeds, 1);
        let (shallow_tests, _, _) = tests(
            &workspace,
            &index,
            &proto_seeds,
            &BTreeSet::new(),
            &shallow_walk,
        );
        assert!(
            shallow_tests
                .iter()
                .any(|&(id, _, _)| name(&index.definitions[id]) == "test_submit_order"),
            "related_tests must reach test_submit_order past --depth 1"
        );

        // 2. `affected schema/base.graphql` and `affected prisma/customer.prisma` trace into TS + Vitest.
        if Grammar::TypeScript.is_available() {
            for (target, expected_sym, expected_test) in [
                (
                    "schema/base.graphql",
                    "resolveInvoice",
                    "\"resolves invoice\"",
                ),
                ("prisma/customer.prisma", "findLedger", "\"finds ledger\""),
            ] {
                let seeds = resolve(&index, target).unwrap().into_seeds();
                let w = walk(&index, &seeds, 4);
                let reached: Vec<&str> = w
                    .levels
                    .iter()
                    .flatten()
                    .filter_map(|r| match r.dependent {
                        Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                        Dependent::Scope(_) => None,
                    })
                    .collect();
                assert!(
                    reached.contains(&expected_sym),
                    "affected {target} missed {expected_sym} in {reached:?}"
                );
                let (found_tests, found_files, _) =
                    tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
                assert!(
                    found_tests
                        .iter()
                        .any(|&(id, _, _)| name(&index.definitions[id]) == expected_test),
                    "affected {target} missed test {expected_test}"
                );
                let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);
                assert!(
                    cmds.iter()
                        .any(|c| c.contains("vitest") && c.contains("web/handlers.test.ts")),
                    "affected {target} missed vitest command: {cmds:?}"
                );
            }
        }

        // 3. `affected db/schema.sql` traces FK child + materialized view + trigger + migration + Python + pytest!
        if Grammar::Sql.is_available() && Grammar::Python.is_available() {
            let sql_seeds = resolve(&index, "db/schema.sql").unwrap().into_seeds();
            let sql_walk = walk(&index, &sql_seeds, 3);
            let sql_reached: Vec<&str> = sql_walk
                .levels
                .iter()
                .flatten()
                .filter_map(|r| match r.dependent {
                    Dependent::Symbol(id) => Some(index.definitions[id].qualified.as_str()),
                    Dependent::Scope(_) => None,
                })
                .collect();
            for expected in [
                "db/relations.sql::order_items",
                "db/relations.sql::active_orders",
                "db/relations.sql::trg_audit_orders",
                "db/migrations/002_idx.sql",
                "backend/repo.py::query_orders",
                "backend/test_orders.py::test_query_orders",
            ] {
                assert!(
                    sql_reached.contains(&expected),
                    "affected db/schema.sql missed {expected} in {sql_reached:?}"
                );
            }
            let (sql_tests, sql_files, _) =
                tests(&workspace, &index, &sql_seeds, &BTreeSet::new(), &sql_walk);
            let (sql_cmds, _) = commands(&workspace, &index, &sql_tests, &sql_files);
            assert!(
                sql_cmds
                    .iter()
                    .any(|c| c == "pytest backend/test_orders.py::test_query_orders"),
                "affected db/schema.sql missed pytest command: {sql_cmds:?}"
            );
        }
    }

    #[test]
    fn affected_propagates_from_openapi_schema_through_endpoint_to_handlers_callers_and_tests() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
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
                    "      properties:\n",
                    "        total:\n",
                    "          $ref: './common.yaml#/components/schemas/Money'\n",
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
                "backend/test_orders.py",
                concat!(
                    "from backend.orders import get_order_handler\n\n",
                    "def test_get_order_handler():\n",
                    "    assert get_order_handler(\"1\")\n",
                ),
            ),
            (
                "web/package.json",
                "{\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
            ),
            (
                "web/orders.ts",
                concat!(
                    "export async function fetchOrder(id: string) {\n",
                    "  return fetch(`/api/v1/orders/${id}`);\n",
                    "}\n",
                ),
            ),
            (
                "web/orders.test.ts",
                concat!(
                    "import { fetchOrder } from './orders';\n",
                    "it('fetches order', () => {\n",
                    "  return fetchOrder('1');\n",
                    "});\n",
                ),
            ),
        ]);

        // Seed from `Money` in `api/common.yaml`:
        // Money -> Order -> getOrder (OpenAPI) -> get_order_handler (Py) & fetchOrder (TS) -> tests!
        let seeds = resolve(&index, "Money").unwrap().into_seeds();
        let w = walk(&index, &seeds, 4);
        let reached: Vec<&str> = w
            .levels
            .iter()
            .flatten()
            .filter_map(|r| match r.dependent {
                Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                Dependent::Scope(_) => None,
            })
            .collect();
        assert!(reached.contains(&"Order"), "missed Order in {reached:?}");
        assert!(
            reached.contains(&"getOrder"),
            "missed getOrder in {reached:?}"
        );

        let (found_tests, found_files, _) = tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);

        if Grammar::Python.is_available() {
            assert!(
                reached.contains(&"get_order_handler"),
                "missed Python handler in {reached:?}"
            );
            assert!(
                test_names.contains(&"test_get_order_handler"),
                "missed Python test in {test_names:?}"
            );
            assert!(
                cmds.iter()
                    .any(|c| c == "pytest backend/test_orders.py::test_get_order_handler"),
                "missed pytest command: {cmds:?}"
            );
        }
        if Grammar::TypeScript.is_available() {
            assert!(
                reached.contains(&"fetchOrder"),
                "missed TS caller in {reached:?}"
            );
            assert!(
                test_names.contains(&"\"fetches order\""),
                "missed TS test in {test_names:?}"
            );
            assert!(
                cmds.iter()
                    .any(|c| c.contains("vitest") && c.contains("web/orders.test.ts")),
                "missed vitest command: {cmds:?}"
            );
        }
    }

    #[test]
    fn affected_traces_rust_trait_and_trait_method_to_callers_concrete_impls_and_tests() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"traitaff\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod scanner;\npub mod worker;\npub mod other;\npub mod runner;\npub mod direct;\n",
            ),
            (
                "src/scanner.rs",
                "pub trait Scanner {\n    fn scan(&self) -> u32;\n}\n",
            ),
            (
                "src/worker.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "pub struct Worker;\n",
                    "impl Scanner for Worker {\n",
                    "    fn scan(&self) -> u32 { 42 }\n",
                    "}\n",
                ),
            ),
            (
                "src/other.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "pub struct OtherWorker;\n",
                    "impl Scanner for OtherWorker {\n",
                    "    fn scan(&self) -> u32 { 7 }\n",
                    "}\n",
                ),
            ),
            (
                "src/runner.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "pub fn via_dyn(s: &dyn Scanner) -> u32 { s.scan() }\n",
                    "pub fn via_generic<T: Scanner>(s: &T) -> u32 { s.scan() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    use crate::worker::Worker;\n",
                    "    #[test]\n",
                    "    fn test_dyn() { assert_eq!(via_dyn(&Worker), 42); }\n",
                    "    #[test]\n",
                    "    fn test_generic() { assert_eq!(via_generic(&Worker), 42); }\n",
                    "}\n",
                ),
            ),
            (
                "src/direct.rs",
                concat!(
                    "use crate::scanner::Scanner;\n",
                    "use crate::worker::Worker;\n",
                    "pub fn direct_worker(w: &Worker) -> u32 { w.scan() }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_direct() { assert_eq!(direct_worker(&Worker), 42); }\n",
                    "}\n",
                ),
            ),
        ]);

        // 1. Target `Scanner::scan` -> reaches callers (`via_dyn`, `via_generic`),
        //    concrete impls (`Worker::scan`, `OtherWorker::scan`), `direct_worker`, and all 3 tests!
        let method_seeds = resolve(&index, "Scanner::scan").unwrap().into_seeds();
        let method_walk = walk(&index, &method_seeds, 2);
        let reached_names = |w: &Walk<'_>| -> Vec<&str> {
            w.levels
                .iter()
                .flatten()
                .filter_map(|r| match r.dependent {
                    Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                    Dependent::Scope(_) => None,
                })
                .collect()
        };
        let reached = reached_names(&method_walk);
        for expected in [
            "runner::via_dyn",
            "runner::via_generic",
            "worker::Worker::scan",
            "other::OtherWorker::scan",
            "direct::direct_worker",
        ] {
            assert!(
                reached.contains(&expected),
                "affected Scanner::scan missed {expected}: {reached:?}"
            );
        }
        let secs = distance_sections(&index, &method_walk, Some(method_seeds[0]));
        assert!(
            secs[0]
                .lines
                .iter()
                .any(|l| l.contains("Worker::scan") && l.contains("dispatch")),
            "distance section must label trait dispatch cleanly: {:?}",
            secs[0].lines
        );
        let (found_tests, _, _) = tests(
            &workspace,
            &index,
            &method_seeds,
            &BTreeSet::new(),
            &method_walk,
        );
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        for expected in ["test_dyn", "test_generic", "test_direct"] {
            assert!(
                test_names.iter().any(|n| n.ends_with(expected)),
                "affected Scanner::scan tests missed {expected}: {test_names:?}"
            );
        }

        // 2. Target `Scanner` trait itself -> reaches callers, concrete impls, and all 3 tests!
        let trait_seeds = resolve(&index, "Scanner").unwrap().into_seeds();
        let trait_walk = walk(&index, &trait_seeds, 2);
        let trait_reached = reached_names(&trait_walk);
        for expected in [
            "runner::via_dyn",
            "runner::via_generic",
            "worker::Worker::scan",
            "other::OtherWorker::scan",
            "direct::direct_worker",
        ] {
            assert!(
                trait_reached.contains(&expected),
                "affected Scanner missed {expected}: {trait_reached:?}"
            );
        }
        assert!(
            !trait_reached.contains(&"scanner::Scanner::scan"),
            "trait's own nested method must not be listed as dependent: {trait_reached:?}"
        );
        let (trait_tests, _, _) = tests(
            &workspace,
            &index,
            &trait_seeds,
            &BTreeSet::new(),
            &trait_walk,
        );
        let trait_test_names: Vec<&str> = trait_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        for expected in ["test_dyn", "test_generic", "test_direct"] {
            assert!(
                trait_test_names.iter().any(|n| n.ends_with(expected)),
                "affected Scanner tests missed {expected}: {trait_test_names:?}"
            );
        }

        // 3. SOUNDNESS: targeting `Worker::scan` reaches `direct_worker`, `Scanner::scan`,
        //    `via_dyn`, `via_generic` without leaking into sibling `OtherWorker::scan`!
        let impl_seeds = resolve(&index, "Worker::scan").unwrap().into_seeds();
        let impl_walk = walk(&index, &impl_seeds, 2);
        let impl_reached = reached_names(&impl_walk);
        for expected in [
            "direct::direct_worker",
            "scanner::Scanner::scan",
            "runner::via_dyn",
            "runner::via_generic",
        ] {
            assert!(
                impl_reached.contains(&expected),
                "affected Worker::scan missed {expected}: {impl_reached:?}"
            );
        }
        assert!(
            !impl_reached.contains(&"other::OtherWorker::scan"),
            "affected Worker::scan must NOT bleed into sibling OtherWorker::scan: {impl_reached:?}"
        );
    }

    #[test]
    fn affected_external_trait_impl_reaches_type_callers_and_tests_soundly() {
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"extaff\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "pub mod report;\npub mod api;\n"),
            (
                "src/report.rs",
                concat!(
                    "use std::fmt;\n",
                    "pub struct Report { pub count: usize }\n",
                    "impl Report {\n",
                    "    pub fn new(count: usize) -> Self { Self { count } }\n",
                    "    fn format_detail(&self) -> usize { self.count * 2 }\n",
                    "    pub fn dead_helper(&self) -> usize { 999 }\n",
                    "}\n",
                    "impl fmt::Display for Report {\n",
                    "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n",
                    "        write!(f, \"{}\", self.format_detail())\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "src/api.rs",
                concat!(
                    "use crate::report::Report;\n",
                    "pub fn render_report(r: &Report) -> String { format!(\"{r}\") }\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_render_report() {\n",
                    "        let r = Report::new(3);\n",
                    "        assert_eq!(render_report(&r), \"6\");\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ]);

        // External trait impl `Report::fmt` and its private helper `Report::format_detail`
        // bridge to `Report` -> `render_report` and `test_render_report`.
        for sym in ["Report::fmt", "Report::format_detail"] {
            let seeds = resolve(&index, sym).unwrap().into_seeds();
            let w = walk_with_external_traits(&index, &seeds, 2);
            let reached: Vec<&str> = w
                .levels
                .iter()
                .flatten()
                .filter_map(|r| match r.dependent {
                    Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                    Dependent::Scope(_) => None,
                })
                .collect();
            assert!(
                reached.contains(&"api::render_report"),
                "affected {sym} missed api::render_report: {reached:?}"
            );
            let (found_tests, _, _) = tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
            assert!(
                found_tests
                    .iter()
                    .any(|&(id, _, _)| name(&index.definitions[id]).ends_with("test_render_report")),
                "affected {sym} missed test_render_report: {found_tests:?}"
            );
        }

        // SOUNDNESS: inherent `Report::dead_helper` must NEVER bridge through `Report`!
        let dead_seeds = resolve(&index, "Report::dead_helper").unwrap().into_seeds();
        let dead_walk = walk_with_external_traits(&index, &dead_seeds, 2);
        assert!(
            dead_walk.levels.is_empty(),
            "inherent dead_helper must have 0 dependents"
        );
        let (dead_tests, _, _) = tests(
            &workspace,
            &index,
            &dead_seeds,
            &BTreeSet::new(),
            &dead_walk,
        );
        assert!(
            dead_tests.is_empty(),
            "inherent dead_helper must have 0 tests: {dead_tests:?}"
        );
    }

    #[test]
    fn affected_bridges_cpp_and_c_header_to_impl_callers_and_tests() {
        if !Grammar::Cpp.is_available() || !Grammar::C.is_available() {
            return;
        }
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "cpp/order.hpp",
                concat!(
                    "#pragma once\n",
                    "class OrderService {\n",
                    "public:\n",
                    "  void create();\n",
                    "  void validate();\n",
                    "};\n",
                ),
            ),
            (
                "cpp/order.cpp",
                concat!(
                    "#include \"order.hpp\"\n\n",
                    "void OrderService::validate() {}\n",
                    "void OrderService::create() {\n",
                    "  this->validate();\n",
                    "}\n",
                ),
            ),
            (
                "cpp/main.cpp",
                concat!(
                    "#include <memory>\n",
                    "#include \"order.hpp\"\n\n",
                    "void dispatch_cpp_order() {\n",
                    "  std::unique_ptr<OrderService> svc = std::make_unique<OrderService>();\n",
                    "  svc->create();\n",
                    "}\n",
                ),
            ),
            (
                "tests/order_test.cpp",
                concat!(
                    "#include \"../cpp/order.hpp\"\n",
                    "void test_create_order() {\n",
                    "  OrderService svc;\n",
                    "  svc.create();\n",
                    "}\n",
                ),
            ),
            (
                "c/api.h",
                "int compute_tax(int cents);\nint total_with_tax(int cents);\n",
            ),
            (
                "c/api.c",
                concat!(
                    "#include \"api.h\"\n",
                    "int compute_tax(int cents) { return cents / 10; }\n",
                    "int total_with_tax(int cents) { return cents + compute_tax(cents); }\n",
                ),
            ),
            (
                "tests/api_test.c",
                concat!(
                    "#include \"../c/api.h\"\n",
                    "int test_tax(void) { return total_with_tax(100); }\n",
                ),
            ),
        ]);

        // 1. Starting from `cpp/order.cpp::OrderService::validate` traverses:
        //    validate (.cpp) -> validate (.hpp) -> create (.cpp) -> create (.hpp) -> dispatch_cpp_order & tests/order_test.cpp.
        let val_seeds = resolve(&index, "OrderService::validate")
            .unwrap()
            .into_seeds();
        let val_walk = walk(&index, &val_seeds, 4);
        let val_reached: Vec<&str> = val_walk
            .levels
            .iter()
            .flatten()
            .filter_map(|r| match r.dependent {
                Dependent::Symbol(id) => Some(index.definitions[id].qualified.as_str()),
                Dependent::Scope(_) => None,
            })
            .collect();
        for expected in [
            "cpp/order.hpp::OrderService::validate",
            "cpp/order.cpp::OrderService::create",
            "cpp/order.hpp::OrderService::create",
            "cpp/main.cpp::dispatch_cpp_order",
            "tests/order_test.cpp::test_create_order",
        ] {
            assert!(
                val_reached.contains(&expected),
                "affected OrderService::validate missed {expected} in {val_reached:?}"
            );
        }
        let (_, val_files, _) = tests(&workspace, &index, &val_seeds, &BTreeSet::new(), &val_walk);
        assert!(
            val_files.contains_key("tests/order_test.cpp"),
            "affected OrderService::validate missed tests/order_test.cpp: {val_files:?}"
        );

        // 2. Starting from header `c/api.h::compute_tax` traverses to `c/api.c::compute_tax` ->
        //    `c/api.c::total_with_tax` -> `c/api.h::total_with_tax` -> `tests/api_test.c`!
        let tax_seeds = resolve(&index, "c/api.h::compute_tax")
            .unwrap()
            .into_seeds();
        let tax_walk = walk(&index, &tax_seeds, 4);
        let tax_reached: Vec<&str> = tax_walk
            .levels
            .iter()
            .flatten()
            .filter_map(|r| match r.dependent {
                Dependent::Symbol(id) => Some(index.definitions[id].qualified.as_str()),
                Dependent::Scope(_) => None,
            })
            .collect();
        for expected in [
            "c/api.c::compute_tax",
            "c/api.c::total_with_tax",
            "c/api.h::total_with_tax",
            "tests/api_test.c::test_tax",
        ] {
            assert!(
                tax_reached.contains(&expected),
                "affected c/api.h::compute_tax missed {expected} in {tax_reached:?}"
            );
        }
        let (_, tax_files, _) = tests(&workspace, &index, &tax_seeds, &BTreeSet::new(), &tax_walk);
        assert!(
            tax_files.contains_key("tests/api_test.c"),
            "affected c/api.h::compute_tax missed tests/api_test.c: {tax_files:?}"
        );
    }

    #[test]
    fn affected_propagates_from_asyncapi_schemas_through_messages_channels_to_code_and_tests() {
        for kind in ["channel", "operation", "message"] {
            assert!(is_member(kind), "is_member({kind:?}) must be true");
        }
        let (_dir, workspace, index) = write_canonical_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"evaff\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "events/orders.yaml",
                concat!(
                    "asyncapi: 2.6.0\n",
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
                    "components:\n",
                    "  messages:\n",
                    "    OrderCreated:\n",
                    "      payload:\n",
                    "        $ref: '#/components/schemas/OrderPayload'\n",
                    "  schemas:\n",
                    "    OrderPayload:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        id:\n",
                    "          type: string\n",
                ),
            ),
            (
                "events/users.json",
                concat!(
                    "{\n",
                    "  \"asyncapi\": \"3.0.0\",\n",
                    "  \"channels\": {\n",
                    "    \"userSignedup\": {\n",
                    "      \"address\": \"user/signedup\",\n",
                    "      \"messages\": {\n",
                    "        \"signedUp\": { \"$ref\": \"#/components/messages/UserSignedUp\" }\n",
                    "      }\n",
                    "    }\n",
                    "  },\n",
                    "  \"operations\": {\n",
                    "    \"sendUserSignedup\": {\n",
                    "      \"action\": \"send\",\n",
                    "      \"channel\": { \"$ref\": \"#/channels/userSignedup\" },\n",
                    "      \"messages\": [\n",
                    "        { \"$ref\": \"#/channels/userSignedup/messages/signedUp\" }\n",
                    "      ]\n",
                    "    }\n",
                    "  },\n",
                    "  \"components\": {\n",
                    "    \"messages\": {\n",
                    "      \"UserSignedUp\": {\n",
                    "        \"payload\": { \"$ref\": \"./orders.yaml#/components/schemas/OrderPayload\" }\n",
                    "      }\n",
                    "    }\n",
                    "  }\n",
                    "}\n",
                ),
            ),
            (
                "src/lib.rs",
                concat!(
                    "pub const ORDERS_CREATED: &str = \"orders.created\";\n",
                    "pub fn publish_order_created(id: &str) -> (&'static str, &str) {\n",
                    "    (ORDERS_CREATED, id)\n",
                    "}\n",
                    "#[cfg(test)]\n",
                    "mod tests {\n",
                    "    use super::*;\n",
                    "    #[test]\n",
                    "    fn test_publish_order_created() {\n",
                    "        assert_eq!(publish_order_created(\"1\").0, ORDERS_CREATED);\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "worker/consumer.py",
                "def on_order_created(event):\n    return event\n",
            ),
            (
                "worker/test_consumer.py",
                concat!(
                    "from worker.consumer import on_order_created\n\n",
                    "def test_on_order_created():\n",
                    "    assert on_order_created({})\n",
                ),
            ),
            (
                "web/package.json",
                "{\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
            ),
            (
                "web/events.ts",
                concat!(
                    "export function sendUserSignedup(userId: string) {\n",
                    "  return { userId };\n",
                    "}\n",
                ),
            ),
            (
                "web/events.test.ts",
                concat!(
                    "import { sendUserSignedup } from './events';\n",
                    "it('sends signup event', () => {\n",
                    "  return sendUserSignedup('42');\n",
                    "});\n",
                ),
            ),
        ]);

        // Seed from `OrderPayload`:
        // OrderPayload -> OrderCreated / UserSignedUp -> publishOrderCreated / onOrderCreated / sendUserSignedup
        // -> Rust / Python / TypeScript code -> tests & runner commands!
        let seeds = resolve(&index, "OrderPayload").unwrap().into_seeds();
        let w = walk(&index, &seeds, 4);
        let reached: Vec<&str> = w
            .levels
            .iter()
            .flatten()
            .filter_map(|r| match r.dependent {
                Dependent::Symbol(id) => Some(name(&index.definitions[id])),
                Dependent::Scope(_) => None,
            })
            .collect();
        for expected in [
            "OrderCreated",
            "UserSignedUp",
            "publishOrderCreated",
            "onOrderCreated",
            "sendUserSignedup",
            "publish_order_created",
        ] {
            assert!(
                reached.contains(&expected),
                "affected OrderPayload missed {expected} in {reached:?}"
            );
        }

        let (found_tests, found_files, _) = tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
        let test_names: Vec<&str> = found_tests
            .iter()
            .map(|&(id, _, _)| name(&index.definitions[id]))
            .collect();
        let (cmds, _) = commands(&workspace, &index, &found_tests, &found_files);

        assert!(
            test_names
                .iter()
                .any(|n| n.ends_with("test_publish_order_created")),
            "affected OrderPayload missed Rust test in {test_names:?}"
        );
        if Grammar::Python.is_available() {
            assert!(
                reached.contains(&"on_order_created"),
                "missed Python consumer in {reached:?}"
            );
            assert!(
                test_names.contains(&"test_on_order_created"),
                "missed Python test in {test_names:?}"
            );
            assert!(
                cmds.iter()
                    .any(|c| c == "pytest worker/test_consumer.py::test_on_order_created"),
                "missed pytest command: {cmds:?}"
            );
        }
        if Grammar::TypeScript.is_available() {
            assert!(
                test_names.contains(&"\"sends signup event\""),
                "missed TS test in {test_names:?}"
            );
            assert!(
                cmds.iter()
                    .any(|c| c.contains("vitest") && c.contains("web/events.test.ts")),
                "missed vitest command: {cmds:?}"
            );
        }

        // Also verify `affected --changes` detects a deleted AsyncAPI channel via `context::deleted_symbols`
        // and traces its surviving Python consumer and test.
        if Grammar::Python.is_available() {
            let root = workspace.root.as_path();
            for args in [
                &["init", "-b", "main"][..],
                &["config", "user.name", "Tester"][..],
                &["config", "user.email", "tester@example.com"][..],
                &["add", "."][..],
                &["commit", "-m", "initial"][..],
            ] {
                let out = workspace.git(args).unwrap();
                assert!(
                    out.status.success(),
                    "git {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&out.stderr)
                );
            }

            fs::write(
                root.join("events/orders.yaml"),
                concat!(
                    "asyncapi: 2.6.0\n",
                    "components:\n",
                    "  messages:\n",
                    "    OrderCreated:\n",
                    "      payload:\n",
                    "        $ref: '#/components/schemas/OrderPayload'\n",
                    "  schemas:\n",
                    "    OrderPayload:\n",
                    "      type: object\n",
                    "      properties:\n",
                    "        id:\n",
                    "          type: string\n",
                ),
            )
            .unwrap();
            let updated_index = Index::open(&workspace).unwrap();
            let (del_seeds, del_section) =
                changed(&workspace, &updated_index, &Since::Head).unwrap();
            let del_text = del_section.lines.join("\n");
            assert!(
                del_text.contains("orders.created [channel]") && del_text.contains("deleted"),
                "affected --changes must detect deleted AsyncAPI channel:\n{del_text}"
            );
            let del_seed_vec: Vec<usize> = del_seeds.all.into_iter().collect();
            let del_walk = walk(&updated_index, &del_seed_vec, 2);
            let (del_tests, _, _) = tests(
                &workspace,
                &updated_index,
                &del_seed_vec,
                &del_seeds.possible,
                &del_walk,
            );
            let del_test_names: Vec<&str> = del_tests
                .iter()
                .map(|&(id, _, _)| name(&updated_index.definitions[id]))
                .collect();
            assert!(
                del_test_names.contains(&"test_on_order_created"),
                "affected --changes after AsyncAPI channel deletion missed Python test: {del_test_names:?}\n{del_text}"
            );
        }
    }

    #[test]
    fn affected_nextjs_sveltekit_orm_sql_go_generics_python_fixtures_and_cpp_templates() {
        let mut files: Vec<(&str, &str)> = vec![(
            "package.json",
            "{\"name\":\"parity\",\"devDependencies\":{\"vitest\":\"^1.0.0\"}}\n",
        )];
        if Grammar::Sql.is_available() && Grammar::TypeScript.is_available() {
            files.extend([
                (
                    "db/schema.sql",
                    "CREATE TABLE purchase_orders (id INT PRIMARY KEY);\n",
                ),
                (
                    "prisma/schema.prisma",
                    "model PurchaseOrder { id Int @id }\n",
                ),
                (
                    "src/repo/orders.ts",
                    concat!(
                        "@Entity(\"purchase_orders\")\n",
                        "export class OrderEntity {\n",
                        "  static fetchAll() { return []; }\n",
                        "}\n",
                    ),
                ),
                (
                    "src/app/api/orders/[id]/route.ts",
                    concat!(
                        "import { OrderEntity } from '../../../../repo/orders';\n",
                        "export async function GET() {\n",
                        "  return Response.json(OrderEntity.fetchAll());\n",
                        "}\n",
                    ),
                ),
                (
                    "src/routes/api/items/[id]/+server.ts",
                    "export async function POST() { return Response.json({}); }\n",
                ),
                (
                    "src/web/client.ts",
                    concat!(
                        "export function loadOrder() { return fetch('/api/orders/42'); }\n",
                        "export function postItem() { return ky.post('/api/items/9', { json: {} }); }\n",
                    ),
                ),
                (
                    "src/web/client.test.ts",
                    concat!(
                        "import { loadOrder, postItem } from './client';\n",
                        "it('calls routes', () => { loadOrder(); postItem(); });\n",
                    ),
                ),
            ]);
        }
        if Grammar::Go.is_available() {
            files.extend([
                ("go.mod", "module example.com/affected\n\ngo 1.22\n"),
                (
                    "goapp/repo.go",
                    concat!(
                        "package goapp\n",
                        "type Order struct{}\n",
                        "func (o *Order) Total() int { return 1 }\n",
                        "type Repo[T any] struct { latest *T }\n",
                        "func (r *Repo[T]) Close() {}\n",
                        "func (r *Repo[T]) Flush() {}\n",
                        "func (r *Repo[T]) First() *T { return r.latest }\n",
                        "func RunOrder() int {\n",
                        "\trepo := &Repo[Order]{}\n",
                        "\tdefer repo.Close()\n",
                        "\tgo repo.Flush()\n",
                        "\treturn repo.First().Total()\n",
                        "}\n",
                    ),
                ),
                (
                    "goapp/repo_test.go",
                    "package goapp\nimport \"testing\"\nfunc TestRunOrder(t *testing.T) { RunOrder() }\n",
                ),
            ]);
        }
        if Grammar::Python.is_available() {
            files.extend([
                (
                    "pyapp/svc.py",
                    concat!(
                        "class ApiClient:\n",
                        "    async def fetch(self): return 1\n",
                        "class OrderService:\n",
                        "    def create(self): return 2\n",
                    ),
                ),
                (
                    "pyapp/test_svc.py",
                    concat!(
                        "import pytest\n",
                        "from typing import AsyncIterator\n",
                        "from pyapp.svc import ApiClient, OrderService\n",
                        "@pytest.fixture\n",
                        "def order_service() -> OrderService: return OrderService()\n",
                        "@pytest_asyncio.fixture\n",
                        "async def api_client() -> AsyncIterator[ApiClient]: yield ApiClient()\n",
                        "def test_create(order_service): order_service.create()\n",
                        "async def test_fetch(api_client): await api_client.fetch()\n",
                    ),
                ),
            ]);
        }
        if Grammar::Cpp.is_available() {
            files.extend([
                (
                    "cpp/repo.hpp",
                    concat!(
                        "#pragma once\n",
                        "namespace a::b {\n",
                        "template <typename T>\n",
                        "class Repo {\n",
                        "public:\n",
                        "  void save(const T& item);\n",
                        "  void validate(const T& item);\n",
                        "};\n",
                        "}\n",
                    ),
                ),
                (
                    "cpp/repo.cpp",
                    concat!(
                        "#include \"repo.hpp\"\n",
                        "template <typename T>\n",
                        "void a::b::Repo<T>::validate(const T& item) {}\n",
                        "template <typename T>\n",
                        "void a::b::Repo<T>::save(const T& item) { this->validate(item); }\n",
                    ),
                ),
                (
                    "tests/repo_test.cpp",
                    concat!(
                        "#include \"../cpp/repo.hpp\"\n",
                        "struct Order {};\n",
                        "void test_save_order() {\n",
                        "  a::b::Repo<Order> repo;\n",
                        "  Order o;\n",
                        "  repo.save(o);\n",
                        "}\n",
                    ),
                ),
            ]);
        }

        let (_dir, workspace, index) = write_repo(&files);

        // 1. SQL -> TypeORM owned method -> Next.js GET -> frontend client -> Vitest!
        if Grammar::Sql.is_available() && Grammar::TypeScript.is_available() {
            let sql_seeds = resolve(&index, "db/schema.sql::purchase_orders")
                .unwrap()
                .into_seeds();
            let sql_walk = walk(&index, &sql_seeds, 4);
            let sql_reached: Vec<&str> = sql_walk
                .levels
                .iter()
                .flatten()
                .filter_map(|r| match r.dependent {
                    Dependent::Symbol(id) => Some(index.definitions[id].qualified.as_str()),
                    Dependent::Scope(_) => None,
                })
                .collect();
            for expected in [
                "prisma/schema.prisma::PurchaseOrder",
                "src/repo/orders.ts::OrderEntity",
                "src/app/api/orders/[id]/route.ts::GET",
                "src/web/client.ts::loadOrder",
            ] {
                assert!(
                    sql_reached.contains(&expected),
                    "affected SQL table missed {expected} in {sql_reached:?}"
                );
            }
            let (sql_tests, sql_files, _) =
                tests(&workspace, &index, &sql_seeds, &BTreeSet::new(), &sql_walk);
            let (sql_cmds, _) = commands(&workspace, &index, &sql_tests, &sql_files);
            assert!(
                sql_cmds
                    .iter()
                    .any(|c| c.contains("vitest") && c.contains("src/web/client.test.ts")),
                "affected SQL table missed Vitest command: {sql_cmds:?}"
            );

            // SvelteKit POST -> ky.post client -> Vitest!
            let sk_seeds = resolve(&index, "src/routes/api/items/[id]/+server.ts::POST")
                .unwrap()
                .into_seeds();
            let sk_walk = walk(&index, &sk_seeds, 2);
            let (sk_tests, sk_files, _) =
                tests(&workspace, &index, &sk_seeds, &BTreeSet::new(), &sk_walk);
            let (sk_cmds, _) = commands(&workspace, &index, &sk_tests, &sk_files);
            assert!(
                sk_cmds
                    .iter()
                    .any(|c| c.contains("vitest") && c.contains("src/web/client.test.ts")),
                "affected SvelteKit POST missed Vitest command: {sk_cmds:?}"
            );
        }

        // 2. Go generic `defer`/`go`/return-type methods -> `go test`.
        if Grammar::Go.is_available() {
            for sym in [
                "goapp/repo.go::Repo::Close",
                "goapp/repo.go::Repo::Flush",
                "goapp/repo.go::Order::Total",
            ] {
                let seeds = resolve(&index, sym).unwrap().into_seeds();
                let w = walk(&index, &seeds, 3);
                let (t, tf, _) = tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
                let (cmds, _) = commands(&workspace, &index, &t, &tf);
                assert!(
                    cmds.iter()
                        .any(|c| c.contains("go test") && c.contains("TestRunOrder")),
                    "affected Go {sym} missed go test command: {cmds:?}"
                );
            }
        }

        // 3. Python `@pytest.fixture` + `@pytest_asyncio.fixture` -> `pytest`.
        if Grammar::Python.is_available() {
            for (sym, expected_cmd) in [
                (
                    "pyapp/svc.py::OrderService::create",
                    "pytest pyapp/test_svc.py::test_create",
                ),
                (
                    "pyapp/svc.py::ApiClient::fetch",
                    "pytest pyapp/test_svc.py::test_fetch",
                ),
            ] {
                let seeds = resolve(&index, sym).unwrap().into_seeds();
                let w = walk(&index, &seeds, 2);
                let (t, tf, _) = tests(&workspace, &index, &seeds, &BTreeSet::new(), &w);
                let (cmds, _) = commands(&workspace, &index, &t, &tf);
                assert!(
                    cmds.iter().any(|c| c == expected_cmd),
                    "affected Python {sym} missed {expected_cmd}: {cmds:?}"
                );
            }
        }

        // 4. C++ templated nested-namespace `.cpp` -> `.hpp` -> `tests/repo_test.cpp`.
        if Grammar::Cpp.is_available() {
            let cpp_seeds = resolve(&index, "cpp/repo.cpp::a::b::Repo::validate")
                .unwrap()
                .into_seeds();
            let cpp_walk = walk(&index, &cpp_seeds, 5);
            let cpp_reached: Vec<&str> = cpp_walk
                .levels
                .iter()
                .flatten()
                .filter_map(|r| match r.dependent {
                    Dependent::Symbol(id) => Some(index.definitions[id].qualified.as_str()),
                    Dependent::Scope(_) => None,
                })
                .collect();
            for expected in [
                "cpp/repo.hpp::Repo::validate",
                "cpp/repo.cpp::a::b::Repo::save",
                "cpp/repo.hpp::Repo::save",
                "tests/repo_test.cpp::test_save_order",
            ] {
                assert!(
                    cpp_reached.contains(&expected),
                    "affected C++ templated validate missed {expected} in {cpp_reached:?}"
                );
            }
        }
    }
}
